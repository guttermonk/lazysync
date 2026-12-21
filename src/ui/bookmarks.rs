//! The bookmark list: the screen lazysync opens on.
//!
//! What it shows is a name, a protocol badge, and the `local ↔ remote` pair of
//! paths. What it deliberately does *not* show is the connection
//! configuration -- host, port, username, key file. Those live in the form, on
//! their own page, because a list of hosts and usernames is a list of things
//! an onlooker can read, and because the thing you are picking between is
//! which *connection*, not which hostname.

use ratatui::{
    layout::{Constraint, Layout, Rect},
    style::{Modifier, Style},
    text::{Line, Span},
    widgets::{Block, Cell, Paragraph, Row, Table, TableState, Wrap},
    Frame,
};

use super::{hint, shorten_path, HitMap, Target};
use crate::{
    app::App,
    keys::{Action, Mode},
};

/// Column headings. Short on purpose: a heading wider than the column it
/// names sets the floor for that column, so "protocol" over `sftp` would cost
/// four characters of path on every row to say what the row already shows.
const NAME_HEADER: &str = "connection";
const VIA_HEADER: &str = "via";

/// One blank column between neighbours, which is also ratatui's default.
/// Named because the width arithmetic has to account for it.
const COLUMN_SPACING: usize = 1;

/// How wide a column has to be to hold its heading and its contents.
///
/// `cap` is the point past which one long value stops being worth the room it
/// takes from everything else; the heading is never truncated, since a
/// shortened heading is noise rather than information.
fn column_width(header: &str, contents: impl Iterator<Item = usize>, cap: usize) -> usize {
    let widest = contents.max().unwrap_or(0);
    widest.min(cap.max(header.len())).max(header.len())
}

/// How to divide the leftover room between the local and remote paths.
///
/// Not down the middle. A remote path is usually `~` and a local one is
/// usually long, so an even split spent half the row saying nothing while
/// eliding the half that had something to say. Each column takes what it
/// needs when both fit, and when they do not the shortfall is shared in
/// proportion to what each was asking for -- so the long one gives up more
/// columns than the short one, and neither is squeezed to nothing.
fn path_widths(paths: &[(String, String)], available: usize) -> (usize, usize) {
    let widest = |f: fn(&(String, String)) -> &String| {
        paths
            .iter()
            .map(|pair| f(pair).chars().count())
            .max()
            .unwrap_or(0)
    };

    let local = widest(|pair| &pair.0).max("local".len());
    let remote = widest(|pair| &pair.1).max("remote".len());

    if local + remote <= available {
        return (local, remote);
    }

    let wanted = local + remote;
    let scaled = available * local / wanted.max(1);
    (scaled, available.saturating_sub(scaled))
}

pub fn draw(frame: &mut Frame<'_>, app: &App, area: Rect, hits: &mut HitMap) {
    let [body, hints_area] =
        Layout::vertical([Constraint::Min(3), Constraint::Length(2)]).areas(area);

    let palette = &app.palette;
    let visible = app.visible_bookmarks();

    let title = if app.bookmark_filter.is_empty() {
        " connections ".to_string()
    } else {
        format!(" connections matching {:?} ", app.bookmark_filter)
    };

    let block = Block::bordered()
        .border_style(Style::default().fg(palette.border_focused))
        .title_top(Line::from(Span::styled(
            title,
            Style::default()
                .fg(palette.accent)
                .add_modifier(Modifier::BOLD),
        )));
    let inner = block.inner(body);
    frame.render_widget(block, body);

    if visible.is_empty() {
        let keymap = app.keymaps.get(Mode::Bookmarks);
        // Both sentences name a key, so both have to ask the keymap for it.
        // This empty state is the first thing a new user reads, and it was
        // telling them to press the default key rather than their own.
        let message = if app.store.bookmarks.is_empty() {
            let press = hint::key_for(keymap, Action::NewItem).map_or_else(
                || {
                    "  Nothing is bound to \"new connection\" in your keymap -- see `?`."
                        .to_string()
                },
                |key| format!("  Press {key} to add one."),
            );
            format!(
                "  No saved connections yet.\n\n{press} Connection details are entered on that \
                 page -- this list only ever shows the name."
            )
        } else {
            hint::key_for(keymap, Action::Cancel).map_or_else(
                || "  Nothing matches that filter.".to_string(),
                |key| format!("  Nothing matches that filter. Press {key} to clear it."),
            )
        };
        frame.render_widget(
            Paragraph::new(message)
                .style(Style::default().fg(palette.dim))
                .wrap(Wrap { trim: false }),
            inner,
        );
        draw_hints(frame, app, hints_area);
        return;
    }

    // Sized to what is actually in them, rather than to a guess. The name
    // column used to be `Min(12)` next to two 40% path columns, which left it
    // *exactly* twelve: the percentages took their share first and a
    // connection called "Delta Gear Sandbox" was shown as "Delta Gear S"
    // while two thirds of the row sat empty.
    let name_width = column_width(
        NAME_HEADER,
        visible.iter().map(|(_, b)| b.name.chars().count()),
        // A third of the row at most. A single long name must not squeeze
        // the paths out of existence for every other line.
        (inner.width / 3) as usize,
    );
    let scheme_width = column_width(
        VIA_HEADER,
        visible.iter().map(|(_, b)| b.protocol.scheme().len()),
        inner.width as usize,
    );

    // The paths, with `~` for the home directory but nothing elided yet: how
    // wide each column wants to be is a question about what is in it.
    let paths: Vec<(String, String)> = visible
        .iter()
        .map(|(_, bookmark)| {
            let full =
                |path: &std::path::Path| shorten_path(&path.display().to_string(), usize::MAX);
            (
                bookmark
                    .local_path
                    .as_ref()
                    .map_or_else(|| "-".into(), |p| full(p)),
                bookmark
                    .remote_path
                    .as_ref()
                    .map_or_else(|| "~".into(), |p| full(p)),
            )
        })
        .collect();

    // What is left over, shared by the two paths. The subtraction covers the
    // arrow between them and the one column of spacing on either side of
    // every column.
    let for_paths =
        (inner.width as usize).saturating_sub(name_width + scheme_width + 1 + COLUMN_SPACING * 4);
    let (local_width, remote_width) = path_widths(&paths, for_paths);

    let selected = app.bookmark_cursor.min(visible.len().saturating_sub(1));

    let rows: Vec<Row<'_>> = visible
        .iter()
        .zip(&paths)
        .map(|((_, bookmark), (local, remote))| {
            let local = shorten_path(local, local_width);
            let remote = shorten_path(remote, remote_width);

            // No weight of its own. Emphasis on this screen belongs to the
            // cursor and to nothing else: `cursor = "bold"` bolds the row it
            // is on, so the selected name is the bold one and the rest are
            // plain.
            //
            // Setting it per row cannot work, and the attempt is worth
            // recording. The highlight style is *patched over* the cells, so
            // bold added there cannot be taken away here -- a name marked
            // plain because it was selected came back bold anyway, and every
            // row looked identical again. The row style decides; the cell
            // only gets to not fight it.
            let name_style = Style::default().fg(palette.fg);

            Row::new(vec![
                Cell::from(Line::from(Span::styled(bookmark.name.clone(), name_style))),
                Cell::from(Line::from(Span::styled(
                    bookmark.protocol.scheme().to_string(),
                    Style::default().fg(if bookmark.protocol.is_implemented() {
                        palette.accent
                    } else {
                        // A protocol that cannot connect yet is marked rather
                        // than hidden, so a bookmark for one is not a mystery
                        // failure at open time.
                        palette.warn
                    }),
                ))),
                Cell::from(Line::from(Span::styled(
                    local,
                    Style::default().fg(palette.dim),
                ))),
                Cell::from(Line::from(Span::styled(
                    "\u{2194}",
                    Style::default().fg(palette.dim),
                ))),
                Cell::from(Line::from(Span::styled(
                    remote,
                    Style::default().fg(palette.dim),
                ))),
            ])
        })
        .collect();

    let header_style = Style::default().fg(palette.dim);
    let header = Row::new(vec![
        Cell::from(Span::styled(NAME_HEADER, header_style)),
        Cell::from(Span::styled(VIA_HEADER, header_style)),
        Cell::from(Span::styled("local", header_style)),
        // The arrow column, one character wide and self-explanatory.
        Cell::from(""),
        Cell::from(Span::styled("remote", header_style)),
    ]);

    let table = Table::new(
        rows,
        [
            Constraint::Length(name_width as u16),
            Constraint::Length(scheme_width as u16),
            Constraint::Length(local_width as u16),
            Constraint::Length(1),
            Constraint::Length(remote_width as u16),
        ],
    )
    .header(header)
    .column_spacing(COLUMN_SPACING as u16)
    .row_highlight_style(palette.cursor_style());

    let mut state = TableState::default().with_selected(Some(selected));
    frame.render_stateful_widget(table, inner, &mut state);

    // A line lower than `inner`, because the header occupies the first one.
    // A hit map that forgot it would answer every click with the connection
    // above the one that was clicked -- see `tests/mouse.rs`.
    let entries = Rect {
        y: inner.y + 1,
        height: inner.height.saturating_sub(1),
        ..inner
    };
    hits.rows(entries, state.offset(), visible.len(), Target::Bookmark);

    draw_hints(frame, app, hints_area);
}

/// A line of key hints, plus what opening the selected entry will do.
///
/// The second part matters: it is how the screen stays honest about the fact
/// that most connections open without asking for anything, while a
/// password-auth one will prompt.
fn draw_hints(frame: &mut Frame<'_>, app: &App, area: Rect) {
    let palette = &app.palette;

    let hints = hint::line(
        app.keymaps.get(Mode::Bookmarks),
        &[
            (Action::OpenItem, "open"),
            (Action::NewItem, "new"),
            (Action::EditItem, "edit"),
            (Action::DeleteItem, "delete"),
            (Action::Search, "filter"),
            (Action::Cancel, "local browser"),
            (Action::Help, "help"),
        ],
    );
    let mut lines = vec![Line::from(Span::styled(
        format!(" {hints}"),
        Style::default().fg(palette.dim),
    ))];

    if let Some(bookmark) = app.selected_bookmark() {
        // The built-in entry has no auth to describe, so it says what it is
        // for instead -- which is the question somebody looking at a row
        // called "Local transfer" in a list of servers is actually asking.
        let what = if bookmark.builtin {
            "two directories on this machine -- no connection needed".to_string()
        } else if !bookmark.protocol.is_implemented() {
            format!("{} is not supported yet", bookmark.protocol)
        } else if bookmark.needs_password_prompt() {
            "will ask for a password".to_string()
        } else if bookmark.remember_password {
            // "or it asks" rather than a keyring lookup per frame: nothing is
            // stored until a connection has worked once, so the first open
            // after ticking the box does prompt.
            "password from the keyring, or it asks".to_string()
        } else {
            format!("{} auth, no password needed", bookmark.auth)
        };

        lines.push(Line::from(Span::styled(
            format!("  {what}"),
            Style::default().fg(palette.dim),
        )));
    }

    frame.render_widget(Paragraph::new(lines), area);
}

#[cfg(test)]
mod tests {
    use ratatui::{backend::TestBackend, Terminal};

    use super::{column_width, path_widths, NAME_HEADER};
    use crate::{app::App, config::Config};

    fn pairs(rows: &[(&str, &str)]) -> Vec<(String, String)> {
        rows.iter()
            .map(|(local, remote)| ((*local).to_owned(), (*remote).to_owned()))
            .collect()
    }

    #[test]
    fn a_column_fits_its_widest_entry() {
        assert_eq!(column_width(NAME_HEADER, [4, 24, 9].into_iter(), 40), 24);
    }

    /// The heading is a floor, not a suggestion: a column narrower than its
    /// own heading would truncate the one row that explains the rest.
    #[test]
    fn a_column_is_never_narrower_than_its_heading() {
        assert_eq!(
            column_width(NAME_HEADER, [3].into_iter(), 40),
            NAME_HEADER.len()
        );
    }

    /// And one enormous value does not get to take the row with it.
    #[test]
    fn a_column_stops_at_its_cap() {
        assert_eq!(column_width(NAME_HEADER, [200].into_iter(), 30), 30);
    }

    /// The common shape of this list: a long local path against a remote `~`.
    /// Splitting the leftover evenly elided the half that had something to
    /// say and spent the other half on one character.
    #[test]
    fn the_paths_take_what_they_need_when_there_is_room() {
        let (local, remote) = path_widths(&pairs(&[("~/work/site/public", "~")]), 60);

        assert_eq!(local, "~/work/site/public".len());
        assert_eq!(remote, "remote".len(), "the heading is the floor");
    }

    /// When there is not room, both give something up rather than one being
    /// cut to nothing.
    #[test]
    fn a_shortfall_is_shared_in_proportion() {
        let paths = pairs(&[("/a/very/long/local/path/that/goes/on", "/also/quite/long")]);
        let (local, remote) = path_widths(&paths, 20);

        assert_eq!(local + remote, 20, "every column of the space is used");
        assert!(local > remote, "the longer value keeps the larger share");
        assert!(remote > 0, "and the shorter one is still drawn");
    }

    /// Render the real screen and read the footer off the cells.
    ///
    /// The store is emptied after construction rather than by pointing
    /// `LAZYSYNC_DEV_CONFIG_DIR` at a temp directory: an env var is process
    /// global, so two of these running in parallel would fight over it, and
    /// a test whose result depends on which thread won is the kind of thing
    /// that only shows up in CI.
    fn rendered_with(config_toml: &str) -> String {
        let config: Config = toml::from_str(config_toml).expect("the test config must parse");

        let dir = tempfile::tempdir().unwrap();
        let here = dir.path().to_path_buf();
        let mut app = App::new(config, here.clone(), here).unwrap();
        app.store = Default::default();

        let mut terminal = Terminal::new(TestBackend::new(120, 14)).unwrap();
        terminal
            .draw(|frame| super::draw(frame, &app, frame.area(), &mut Default::default()))
            .unwrap();

        let buffer = terminal.backend().buffer().clone();
        (0..buffer.area.height)
            .map(|y| {
                (0..buffer.area.width)
                    .map(|x| buffer[(x, y)].symbol())
                    .collect::<String>()
            })
            .collect::<Vec<_>>()
            .join("\n")
    }

    /// The reported bug, end to end: the footer and the empty-state sentence
    /// both have to name the rebound key.
    ///
    /// The unit tests in `super::super::hint` cover the rendering rule; this
    /// one covers the wiring, which is where the bug actually was. The footer
    /// logic was correct in the sense that it compiled -- it was a literal
    /// that nothing connected to the keymap at all.
    #[test]
    fn a_rebound_new_connection_key_is_what_the_screen_says() {
        let screen = rendered_with(
            r#"
[keys.bookmarks]
base = [
    ["NewItem", "a"],
    ["OpenItem", "o"],
    ["Cancel", "esc"],
]
"#,
        );

        assert!(
            screen.contains("a new"),
            "the footer must offer the bound key.\n{screen}"
        );
        assert!(
            screen.contains("Press a to add one"),
            "the empty state must name the bound key -- this is the sentence that was \
             telling the user to press `n`.\n{screen}"
        );
        assert!(
            !screen.contains("n new"),
            "`n new` is the literal this replaced, and `n` is not bound here.\n{screen}"
        );
        assert!(
            !screen.contains("Press n to add"),
            "the old empty-state literal must be gone.\n{screen}"
        );
    }

    /// An action nobody bound is not advertised, since the whole point is that
    /// a footer lists keys that work.
    #[test]
    fn an_unbound_action_is_not_advertised() {
        let screen = rendered_with(
            r#"
[keys.bookmarks]
base = [["NewItem", "a"]]
"#,
        );

        assert!(screen.contains("a new"));
        assert!(
            !screen.contains("delete"),
            "DeleteItem is unbound in this map, so the footer must not offer it.\n{screen}"
        );
        assert!(
            !screen.contains("edit"),
            "EditItem is unbound in this map too.\n{screen}"
        );
    }
}
