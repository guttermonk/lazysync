//! Rendering.
//!
//! Widgets are drawn from [`App`] state and never read keys themselves; the
//! help overlay in particular is generated from the live keymap, so it cannot
//! advertise a binding that does not exist.

pub mod archives;
mod bookmarks;
pub mod confirm;
pub mod form;
mod form_view;
mod help;
pub mod hint;
mod hit;
mod keybar;
pub mod log;
mod panes;
mod progress;
mod prompt;
mod question;
mod status;
pub mod text_input;

use ratatui::{
    layout::{Constraint, Layout, Rect},
    style::{Modifier, Style},
    text::{Line, Span},
    widgets::{Clear, Paragraph},
    Frame,
};

pub use hit::{HitMap, Target};

use crate::{
    app::{App, Overlay, Prompt, Screen},
    config::Palette,
};

/// Draw a frame.
pub fn draw(frame: &mut Frame<'_>, app: &mut App) {
    let [body, status_line] =
        Layout::vertical([Constraint::Min(3), Constraint::Length(1)]).areas(frame.area());

    // Rebuilt from scratch every frame, so a click is always answered by the
    // layout the user is looking at rather than by the one before the last
    // resize.
    let mut hits = HitMap::default();

    match app.screen {
        Screen::Bookmarks => bookmarks::draw(frame, app, body, &mut hits),
        Screen::Log => log::draw(
            frame,
            app,
            &app.audit_entries,
            app.log_cursor,
            body,
            &mut hits,
        ),
        Screen::Archives => archives::draw(
            frame,
            app,
            &app.archives,
            app.archive_cursor,
            writing_a_note(app),
            body,
            &mut hits,
        ),
        Screen::Browser => {
            // One row off the panes for the key bar. The browser was the only
            // screen that never said what you could press, which is a poor
            // trade for a single line of listing.
            let [panes_area, keys] =
                Layout::vertical([Constraint::Min(3), Constraint::Length(1)]).areas(body);
            let [left, right] =
                Layout::horizontal([Constraint::Percentage(50), Constraint::Percentage(50)])
                    .areas(panes_area);
            panes::draw(frame, app, [left, right], &mut hits);
            keybar::draw(frame, app, keys);
        }
        Screen::Form => {
            // Cloned because `app` is borrowed mutably by `draw`, and the form
            // renderer needs both it and the palette. A form is a dozen short
            // strings, so the copy costs nothing.
            if let Some(form) = app.form.clone() {
                form_view::draw(frame, app, &form, body, &mut hits);
            }
        }
        Screen::Transfer => {
            if let Some(transfer) = &app.transfer {
                progress::draw(frame, app, transfer, body);
            }
        }
        Screen::Confirm => {
            // Cloned for the same borrow reason as the form. A plan can be
            // large, so this is the one place worth revisiting if a sync of
            // tens of thousands of files ever feels slow to draw.
            if let Some(plan) = app.plan.clone() {
                let cursor = app.plan_cursor;
                let folded = app.folded.clone();
                confirm::draw(frame, app, &plan, cursor, &folded, body, &mut hits);
            }
        }
    }

    status::draw(frame, app, status_line);

    // Every overlay lays a shield over the whole frame before drawing itself.
    // A dialog is modal to the keyboard already -- its mode owns every key --
    // and a mouse that could still reach the pane behind it would be the one
    // input that ignored that.
    if !matches!(app.overlay, Overlay::None) {
        hits.push(frame.area(), Target::Blocked);
    }

    // One that covers the middle of the screen also mutes what it covers.
    if app.overlay.is_modal() {
        dim_behind(frame, app.palette);
    }

    match &app.overlay {
        Overlay::None => {}
        Overlay::Help { scroll } => help::draw(frame, app, *scroll, &mut hits),
        Overlay::Prompt(p) => {
            // A secret gets a window; a note is drawn by the archive screen,
            // in a box with the existing notes above it; everything else
            // keeps the status line. See `prompt` for why the first two are
            // drawn differently, and `draw_prompt_line` for why search in
            // particular stays put.
            if p.kind.is_secret() {
                prompt::draw(frame, app, p);
            } else if writing_a_note(app).is_none() {
                draw_prompt_line(frame, app, status_line, p);
            }
        }
        Overlay::Question(q) => question::draw(frame, app, q, &mut hits),
    }

    app.hits = hits;
}

/// The note being typed, when the archive screen is the one drawing it.
///
/// A note is the one prompt that is not drawn where prompts are drawn. It
/// started on the status line and did not fit: the label named the whole root
/// before a character was typed, and the line does not scroll. It is also the
/// one whose answer wants the other answers in view -- what the last archive
/// was called is the best guide to what to call this one.
fn writing_a_note(app: &App) -> Option<&Prompt> {
    if !matches!(app.screen, Screen::Archives) {
        return None;
    }
    match &app.overlay {
        Overlay::Prompt(prompt) if prompt.kind.is_note() => Some(prompt),
        _ => None,
    }
}

/// Take the colour out of everything already drawn, so that what goes on top
/// of it reads as being on top of it.
///
/// Reported from a zellij popup: the help overlay's border and the panes'
/// borders are the same colour, and where they meet the two read as one
/// shape rather than as a window over a screen. Moving the overlay off the
/// panes' border row fixes the collision; this fixes the cause, which is that
/// a full-strength background competes with the thing in front of it.
///
/// A terminal has no alpha channel to dim with, so this walks the cells
/// already in the frame buffer and restyles them. It therefore has to run
/// *after* everything behind the overlay is drawn and *before* the overlay
/// itself, which is the one place in [`draw`] that is true.
///
/// `palette.bg` rather than a concrete colour: on the default `terminal`
/// preset that is [`ratatui::style::Color::Reset`], so a transparent terminal
/// stays transparent behind the overlay instead of being painted over with a
/// grey rectangle. `Style::reset()` is what clears the modifiers -- bold and
/// reverse are how the cursor row and the focused border shout, and a
/// background still shouting is the whole complaint.
fn dim_behind(frame: &mut Frame<'_>, palette: Palette) {
    let area = frame.area();
    let buffer = frame.buffer_mut();

    for y in area.top()..area.bottom() {
        for x in area.left()..area.right() {
            buffer[(x, y)].set_style(Style::reset().fg(palette.dim).bg(palette.bg));
        }
    }
}

/// Search and the bookmark filter replace the status line rather than
/// floating over the panes, so typing a search does not hide the thing you
/// are searching.
///
/// A password used to be collected here too, and should not have been: this
/// treatment is right for a prompt you read *against* what is behind it, and
/// wrong for one that has stopped the application to ask. That one is
/// [`prompt::draw`].
fn draw_prompt_line(frame: &mut Frame<'_>, app: &App, area: Rect, prompt: &Prompt) {
    frame.render_widget(Clear, area);

    let style = Style::default().fg(app.palette.fg);
    let text = prompt.input.as_str();
    let caret = prompt.input.caret_col();

    // The block stands in for a cursor and sits *at* the caret rather than
    // after the text, which is the whole point of the caret existing: the
    // real terminal cursor stays hidden so it cannot be parked somewhere
    // misleading. At the end of the line there is no character to invert,
    // so the block is drawn on its own there.
    let mut spans = vec![
        Span::styled(prompt.kind.label(), style),
        Span::styled(text.chars().take(caret).collect::<String>(), style),
    ];

    match text.chars().nth(caret) {
        Some(under) => {
            spans.push(Span::styled(
                under.to_string(),
                style.add_modifier(Modifier::REVERSED),
            ));
            spans.push(Span::styled(
                text.chars().skip(caret + 1).collect::<String>(),
                style,
            ));
        }
        None => spans.push(Span::styled("\u{2588}", style)),
    }

    frame.render_widget(Paragraph::new(Line::from(spans)), area);
}

/// A box of at most `width` x `height`, centred in `area`.
///
/// Clamped to the available space so a long path in a narrow terminal shrinks
/// the dialog rather than drawing outside the frame.
fn centered(area: Rect, width: u16, height: u16) -> Rect {
    let width = width.min(area.width);
    let height = height.min(area.height);
    Rect {
        x: area.x + (area.width - width) / 2,
        y: area.y + (area.height - height) / 2,
        width,
        height,
    }
}

/// Fit a path into `max` columns.
///
/// Two steps, in this order:
///
/// 1. Replace the home directory with `~`, which is both shorter and how you
///    think of the path.
/// 2. If it still does not fit, elide from the *left*. The tail of a path is
///    the part that tells you where you are -- truncating the other way leaves
///    you reading `/tmp/claude-1000/-home-greg-Programs-git` and none of the
///    directories you actually navigated into.
pub fn shorten_path(path: &str, max: usize) -> String {
    let shortened = match dirs::home_dir() {
        Some(home) => {
            let home = home.display().to_string();
            match path.strip_prefix(&home) {
                // Only when the next character is a separator, so `/home/greg`
                // does not swallow the `/home/gregory` of a different user.
                Some(rest) if rest.is_empty() || rest.starts_with('/') => format!("~{rest}"),
                _ => path.to_owned(),
            }
        }
        None => path.to_owned(),
    };

    let width = shortened.chars().count();
    if width <= max {
        return shortened;
    }
    if max <= 1 {
        return "\u{2026}".into();
    }

    let tail: String = shortened.chars().skip(width - (max - 1)).collect();
    format!("\u{2026}{tail}")
}

/// Render a timestamp in the reader's own timezone.
///
/// **Every time lazysync shows comes through here**, which is the point: a
/// pane, the confirmation window, the audit log and `lazysync plan` were each
/// formatting a `DateTime<Utc>` directly, and four places that format a time
/// are four places that can disagree about which clock it is on.
///
/// Stored and compared in UTC, shown local. The storage is not negotiable --
/// an FTP `MLSD` reports UTC, SFTP reports epoch seconds, and a comparison
/// between two sides has to be on one clock -- but *showing* UTC made every
/// local file wrong by the reader's offset. Reported from a save made at
/// 18:25 that the pane rendered as `00:12` the following day: a time the
/// user's clock had never displayed, against a file they had just written,
/// with the date a day out as a bonus.
///
/// Both panes convert, so the two columns stay comparable: a remote file
/// written at the same instant as a local one still shows the same time.
pub fn format_time(time: chrono::DateTime<chrono::Utc>) -> String {
    time.with_timezone(&chrono::Local)
        .format("%Y-%m-%d %H:%M")
        .to_string()
}

/// Render a byte count as something a person reads at a glance.
///
/// Binary units, because this is file sizes and every file manager on the
/// platform shows KiB.
pub fn format_size(bytes: u64) -> String {
    const UNITS: [&str; 6] = ["B", "K", "M", "G", "T", "P"];

    if bytes < 1024 {
        return format!("{bytes} B");
    }

    let mut value = bytes as f64;
    let mut unit = 0;
    while value >= 1024.0 && unit < UNITS.len() - 1 {
        value /= 1024.0;
        unit += 1;
    }

    // One decimal below 10 and none above, so the column stays narrow without
    // throwing away the distinction between 1.2M and 1.9M.
    if value < 10.0 {
        format!("{value:.1} {}", UNITS[unit])
    } else {
        format!("{value:.0} {}", UNITS[unit])
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Shown in the reader's timezone, not the one it is stored in.
    ///
    /// The reported shape: a file saved at 18:25 local rendered as `00:12`
    /// the next day, because the pane formatted the `DateTime<Utc>` it
    /// compares with. Pinned against `chrono::Local` rather than a fixed
    /// offset, since the test runs wherever it runs -- what has to be true is
    /// that the string is the local rendering of that instant, whatever the
    /// machine's zone is.
    #[test]
    fn times_are_shown_in_the_local_zone() {
        use chrono::{Local, TimeZone, Utc};

        let instant = Utc.timestamp_opt(1_600_000_000, 0).unwrap();

        assert_eq!(
            format_time(instant),
            instant
                .with_timezone(&Local)
                .format("%Y-%m-%d %H:%M")
                .to_string()
        );
    }

    /// Both sides convert, so a remote file written at the same instant as a
    /// local one still reads as the same time. That is what makes the two
    /// columns of the confirmation window comparable at a glance.
    #[test]
    fn the_same_instant_renders_the_same_from_either_side() {
        use chrono::{FixedOffset, TimeZone, Utc};

        let instant = Utc.timestamp_opt(1_600_000_000, 0).unwrap();
        // The same moment, as a backend in another zone might hand it over.
        let elsewhere = FixedOffset::east_opt(5 * 3600)
            .unwrap()
            .timestamp_opt(1_600_000_000, 0)
            .unwrap()
            .with_timezone(&Utc);

        assert_eq!(format_time(instant), format_time(elsewhere));
    }

    #[test]
    fn sizes_are_human_readable() {
        assert_eq!(format_size(0), "0 B");
        assert_eq!(format_size(512), "512 B");
        assert_eq!(format_size(1024), "1.0 K");
        assert_eq!(format_size(1536), "1.5 K");
        assert_eq!(format_size(20 * 1024), "20 K");
        assert_eq!(format_size(5 * 1024 * 1024), "5.0 M");
        assert_eq!(format_size(1024_u64.pow(4)), "1.0 T");
    }

    #[test]
    fn the_largest_unit_does_not_overflow() {
        // u64::MAX is about 16 EiB; the unit list stops at P, so it should
        // report a large number of petabytes rather than panicking or
        // dividing forever.
        let rendered = format_size(u64::MAX);
        assert!(rendered.ends_with(" P"), "{rendered}");
    }

    /// The tail is the informative end of a path, so that is what survives.
    #[test]
    fn a_long_path_is_elided_from_the_left() {
        let shortened = shorten_path("/tmp/very/long/prefix/that/goes/on/src/api", 20);
        assert!(shortened.starts_with('\u{2026}'), "{shortened}");
        assert!(shortened.ends_with("src/api"), "{shortened}");
        assert_eq!(shortened.chars().count(), 20);
    }

    #[test]
    fn a_short_path_is_left_alone() {
        assert_eq!(shorten_path("/srv/www", 40), "/srv/www");
    }

    #[test]
    fn the_home_directory_becomes_a_tilde() {
        let home = dirs::home_dir().unwrap().display().to_string();
        assert_eq!(shorten_path(&format!("{home}/proj"), 40), "~/proj");
        assert_eq!(shorten_path(&home, 40), "~");
    }

    /// `/home/greg` must not be stripped out of `/home/gregory`.
    #[test]
    fn a_sibling_home_directory_is_not_abbreviated() {
        let home = dirs::home_dir().unwrap().display().to_string();
        let sibling = format!("{home}ory/proj");
        assert_eq!(shorten_path(&sibling, 80), sibling);
    }

    #[test]
    fn an_absurdly_narrow_column_does_not_panic() {
        assert_eq!(shorten_path("/srv/www/html", 1), "\u{2026}");
        assert_eq!(shorten_path("/srv/www/html", 0), "\u{2026}");
    }

    #[test]
    fn a_dialog_wider_than_the_terminal_is_clamped() {
        let area = Rect::new(0, 0, 20, 10);
        let box_ = centered(area, 100, 100);
        assert_eq!(box_.width, 20);
        assert_eq!(box_.height, 10);
        assert_eq!((box_.x, box_.y), (0, 0));
    }

    #[test]
    fn a_dialog_is_centred() {
        let area = Rect::new(0, 0, 20, 10);
        let box_ = centered(area, 10, 4);
        assert_eq!((box_.x, box_.y, box_.width, box_.height), (5, 3, 10, 4));
    }
}
