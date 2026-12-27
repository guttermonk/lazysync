//! The transfer progress screen.
//!
//! Shown while a plan is being applied. Two bars -- the file in flight and
//! the plan as a whole -- plus throughput, ETA and a scrolling list of what
//! has finished.
//!
//! The ETA is absent until there is a measured rate to extrapolate from.
//! A number in the first second is always wrong and people watch it, so
//! showing nothing is the more honest option.

use ratatui::{
    layout::{Constraint, Layout, Rect},
    style::{Modifier, Style},
    text::{Line, Span},
    widgets::{Block, Cell, Gauge, Paragraph, Row, Table, TableState},
    Frame,
};

use super::{format_size, hint, shorten_path};
use crate::{
    app::App,
    config::Palette,
    keys::{Action, Keymap, Mode},
    sync::{
        executor::Outcome,
        // Aliased: `keys::Action` is already `Action` in this file, and a
        // row's action is a different thing entirely.
        plan::Action as PlanAction,
        transfer::{format_duration, State, Transfer},
    },
};

pub fn draw(frame: &mut Frame<'_>, app: &App, transfer: &Transfer, area: Rect) {
    let palette = &app.palette;

    let [header, bars, log, footer] = Layout::vertical([
        Constraint::Length(2),
        // 3 for the bordered per-file gauge plus 1 for the plan bar. A
        // two-row gauge puts its label on the second line and reads as a
        // rendering bug.
        //
        // **Fixed, including when the run ends.** The gauge was briefly
        // removed on a finished run, on the grounds that it had nothing left
        // to describe -- which was true and made the screen worse: a short
        // transfer became a box that flickered into existence and vanished,
        // and the rows below it jumped up to fill the hole. A panel that
        // moves is harder to read than a panel that says it is done.
        Constraint::Length(4),
        Constraint::Min(3),
        Constraint::Length(2),
    ])
    .areas(area);

    draw_header(frame, transfer, palette, header);
    draw_bars(frame, transfer, palette, bars);
    draw_log(frame, transfer, palette, log);
    draw_footer(
        frame,
        transfer,
        palette,
        app.keymaps.get(Mode::Queue),
        footer,
    );
}

fn draw_header(frame: &mut Frame<'_>, transfer: &Transfer, palette: &Palette, area: Rect) {
    let plan = transfer.plan();
    let width = (area.width as usize).saturating_sub(30) / 2;

    let (label, colour) = match transfer.state() {
        State::Running => ("transferring", palette.accent),
        State::Paused => ("PAUSED", palette.warn),
        State::Cancelling => ("cancelling", palette.warn),
        State::Finished => ("done", palette.ok),
    };

    frame.render_widget(
        Paragraph::new(vec![
            Line::from(vec![
                Span::styled(
                    format!(" {label}  "),
                    Style::default().fg(colour).add_modifier(Modifier::BOLD),
                ),
                Span::styled(
                    shorten_path(&plan.source_root.display().to_string(), width),
                    Style::default().fg(palette.fg),
                ),
                Span::styled("  \u{2192}  ", Style::default().fg(palette.accent)),
                Span::styled(
                    shorten_path(&plan.dest_root.display().to_string(), width),
                    Style::default().fg(palette.fg),
                ),
            ]),
            Line::from(Span::styled(
                format!(
                    " {}  \u{b7}  {} of {} done  \u{b7}  {}",
                    // `0 B of 0 B` is what a plan that deletes a hundred and
                    // fifty files and sends nothing had to say for itself.
                    // True, and no use to anyone, so the byte count is left
                    // out where there are no bytes.
                    if transfer.total_bytes() > 0 {
                        format!(
                            "{} of {}",
                            format_size(transfer.bytes_done()),
                            format_size(transfer.total_bytes())
                        )
                    } else {
                        "no bytes to move".to_string()
                    },
                    transfer.rows_done(),
                    transfer.planned_rows(),
                    rate_and_eta(transfer),
                ),
                Style::default().fg(palette.dim),
            )),
        ]),
        area,
    );
}

/// `12 MB/s · 1m 23s left`, or just the elapsed time before a rate exists.
fn rate_and_eta(transfer: &Transfer) -> String {
    let rate = transfer.rate();
    if rate <= 0.0 {
        return format!("{} elapsed", format_duration(transfer.elapsed()));
    }

    match transfer.eta() {
        Some(eta) => format!(
            "{}/s \u{b7} {} left",
            format_size(rate as u64),
            format_duration(eta)
        ),
        None => format!("{}/s", format_size(rate as u64)),
    }
}

fn draw_bars(frame: &mut Frame<'_>, transfer: &Transfer, palette: &Palette, area: Rect) {
    let [current_area, total_area] =
        Layout::vertical([Constraint::Length(3), Constraint::Length(1)]).areas(area);

    // The file in flight -- or, where there is no such thing, what the panel
    // last had to say. Three states, and the one it used to have for all of
    // them was `(between files)`:
    //
    // - **A deletion** has no bytes to show a bar for and nothing in flight
    //   to name, so a mirror removing a hundred and fifty files showed that
    //   placeholder for its whole run: a screen with no evidence on it that
    //   anything was happening. It names the last row instead.
    // - **A finished run** is not between anything. It says so.
    // - **Genuinely between two files**, which is what the words were for and
    //   is a flicker on any ordinary transfer.
    let current = transfer.current();
    let finished = matches!(transfer.state(), State::Finished);
    let room = (area.width as usize).saturating_sub(24);

    let title = match (&current, finished, transfer.last_done()) {
        (Some(c), _, _) => format!(" {} ", shorten_path(&c.path.display().to_string(), room)),
        (None, true, _) => " (done) ".to_string(),
        (None, false, Some((action, path))) => format!(
            " {} {} ",
            match action {
                PlanAction::Delete => "deleted",
                PlanAction::CreateDir => "made",
                _ => "done",
            },
            shorten_path(&path.display().to_string(), room)
        ),
        (None, false, None) => " (between files) ".to_string(),
    };

    // **What the box is**, said in the corner where it costs nothing. The
    // question it was asked -- "what is this bar?" -- is a fair one about a
    // panel whose title is a filename and whose contents are a percentage of
    // something the screen never names.
    let what = Line::from(Span::styled(
        " per-file progress ",
        Style::default().fg(palette.dim),
    ))
    .right_aligned();

    // The bar belongs to the file in flight. A row with none -- a deletion,
    // which is done or not done -- leaves it empty rather than inventing
    // motion for it; the aggregate bar below is the one that moves, and with
    // deletions counted it now does. A finished run fills it, because the
    // last file it describes did finish.
    let fraction = match (&current, finished) {
        (Some(c), _) => c.fraction(),
        (None, true) => 1.0,
        (None, false) => 0.0,
    };

    frame.render_widget(
        Gauge::default()
            .block(
                Block::bordered()
                    .border_style(Style::default().fg(palette.border))
                    .title_top(Line::from(Span::styled(
                        title,
                        Style::default().fg(palette.fg),
                    )))
                    .title_top(what),
            )
            .gauge_style(Style::default().fg(if finished { palette.ok } else { palette.accent }))
            .ratio(fraction)
            .label(current.map_or_else(
                || if finished { "done" } else { "-" }.to_string(),
                |c| format!("{} / {}", format_size(c.done), format_size(c.total)),
            )),
        current_area,
    );

    draw_plan_bar(frame, transfer, palette, total_area);
}

/// The whole plan, in one row.
fn draw_plan_bar(frame: &mut Frame<'_>, transfer: &Transfer, palette: &Palette, area: Rect) {
    frame.render_widget(
        Gauge::default()
            .gauge_style(Style::default().fg(match transfer.state() {
                State::Paused | State::Cancelling => palette.warn,
                _ => palette.ok,
            }))
            .ratio(transfer.fraction())
            .label(format!("{:.0}% of the plan", transfer.fraction() * 100.0)),
        area,
    );
}

/// What has finished, newest last.
fn draw_log(frame: &mut Frame<'_>, transfer: &Transfer, palette: &Palette, area: Rect) {
    let applied = &transfer.report().applied;

    if applied.is_empty() {
        frame.render_widget(
            Paragraph::new(Line::from(Span::styled(
                "  nothing finished yet",
                Style::default().fg(palette.dim),
            ))),
            area,
        );
        return;
    }

    let rows: Vec<Row<'_>> = applied
        .iter()
        .map(|entry| {
            let (glyph, colour, detail) = match &entry.outcome {
                Outcome::Transferred { bytes } => ("\u{2713}", palette.ok, format_size(*bytes)),
                Outcome::Deleted => ("\u{2717}", palette.danger, "deleted".into()),
                Outcome::MovedToBackup { .. } => {
                    ("\u{2717}", palette.warn, "moved to the backup dir".into())
                }
                Outcome::SkippedStale { why } => ("\u{2013}", palette.warn, why.clone()),
                Outcome::Cancelled { partial_bytes } => (
                    "\u{25a0}",
                    palette.warn,
                    format!("cancelled after {}", format_size(*partial_bytes)),
                ),
                Outcome::Failed { why } => ("!", palette.danger, why.clone()),
                // The one row that ended the run, and it says so rather than
                // sitting in a column of `!` that looks like the rest.
                Outcome::ConnectionLost { why } => (
                    "\u{26a0}",
                    palette.danger,
                    format!("the connection dropped here -- {why}"),
                ),
            };

            Row::new(vec![
                Cell::from(Line::from(Span::styled(glyph, Style::default().fg(colour)))),
                Cell::from(Line::from(Span::styled(
                    shorten_path(
                        &entry.path.display().to_string(),
                        (area.width as usize).saturating_sub(34).max(10),
                    ),
                    Style::default().fg(palette.fg),
                ))),
                Cell::from(Line::from(Span::styled(
                    detail,
                    Style::default().fg(palette.dim),
                ))),
            ])
        })
        .collect();

    let table = Table::new(
        rows,
        [
            Constraint::Length(2),
            Constraint::Min(16),
            Constraint::Length(30),
        ],
    );

    // Scrolled to the end, so the newest line is always visible: a log that
    // stops updating once it fills the pane is worse than none.
    let mut state = TableState::default().with_selected(Some(applied.len().saturating_sub(1)));
    frame.render_stateful_widget(table, area, &mut state);
}

fn draw_footer(
    frame: &mut Frame<'_>,
    transfer: &Transfer,
    palette: &Palette,
    keymap: &Keymap,
    area: Rect,
) {
    let report = transfer.report();
    let failures = report.failures().count();

    let mut lines = Vec::new();

    // A run that stopped says so first, and says it instead of a failure
    // count. "150 failed" was the report when a session died at the first
    // `stat` of a mirror: a statement about a hundred and fifty files when
    // the fact was one dead socket, and one that leaves the reader looking
    // for a hundred and fifty problems.
    if report.not_attempted > 0 {
        lines.push(Line::from(Span::styled(
            format!(
                " the connection dropped -- {} not attempted; run it again once it is back",
                report.not_attempted
            ),
            Style::default()
                .fg(palette.danger)
                .add_modifier(Modifier::BOLD),
        )));
    } else if failures > 0 {
        lines.push(Line::from(Span::styled(
            format!(" {failures} failed -- see the list above"),
            Style::default()
                .fg(palette.danger)
                .add_modifier(Modifier::BOLD),
        )));
    }

    lines.push(Line::from(Span::styled(
        match transfer.state() {
            State::Finished => " any key to return to the browser ".to_string(),
            // `TogglePause` is one action with two labels, since what it does
            // next depends on the state -- and it is omitted entirely when
            // nothing is bound to it, rather than offering a `p` that a
            // replaced `base` map never defined.
            State::Paused => hint::line(
                keymap,
                &[(Action::TogglePause, "resume"), (Action::Cancel, "cancel")],
            ),
            _ => hint::line(
                keymap,
                &[(Action::TogglePause, "pause"), (Action::Cancel, "cancel")],
            ),
        },
        Style::default().fg(palette.dim),
    )));

    frame.render_widget(Paragraph::new(lines), area);
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use super::*;
    use crate::sync::{plan::Plan, DeletePolicy};

    fn empty_transfer() -> Transfer {
        Transfer::new(
            Plan::default(),
            crate::sync::transfer::Settings::transient(DeletePolicy::Remove),
        )
    }

    /// A rate of zero means no measurement yet, so the header shows elapsed
    /// time rather than inventing a throughput.
    #[test]
    fn before_a_rate_exists_the_header_shows_elapsed_time() {
        let transfer = empty_transfer();
        let text = rate_and_eta(&transfer);
        assert!(text.contains("elapsed"), "{text}");
        assert!(!text.contains("/s"), "{text}");
    }

    #[test]
    fn durations_are_readable() {
        assert_eq!(format_duration(Duration::from_secs(5)), "5s");
        assert_eq!(format_duration(Duration::from_secs(125)), "2m 05s");
    }

    #[test]
    fn an_empty_transfer_is_finished_and_reports_a_full_bar() {
        let transfer = empty_transfer();
        assert!(transfer.is_finished());
        assert_eq!(transfer.fraction(), 1.0);
        assert!(
            transfer.eta().is_none(),
            "a finished transfer has no time remaining"
        );
    }

    /// The whole screen, as text.
    fn render(transfer: &Transfer, width: u16, height: u16) -> String {
        use ratatui::{backend::TestBackend, Terminal};

        let dir = tempfile::tempdir().unwrap();
        let here = dir.path().to_path_buf();
        let app =
            crate::app::App::new(crate::config::Config::default(), here.clone(), here).unwrap();

        let mut terminal = Terminal::new(TestBackend::new(width, height)).unwrap();
        terminal
            .draw(|frame| draw(frame, &app, transfer, frame.area()))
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

    /// **A finished run says it is done, in a panel that stays put.**
    ///
    /// Reported twice. First as an empty gauge titled `(between files)` under
    /// a header reading `done`, which is a thing still waiting to happen.
    /// Then, once it was removed on a finished run, as a box that flickered
    /// into existence and vanished on any short transfer -- taking the rows
    /// below it up three lines as it went. A panel that moves is harder to
    /// read than one that says what state it is in.
    #[test]
    fn a_finished_run_says_done_rather_than_vanishing() {
        let drawn = render(&empty_transfer(), 80, 14);

        assert!(
            !drawn.contains("between files"),
            "a finished run is not between anything:\n{drawn}"
        );
        assert!(
            drawn.contains("(done)"),
            "it has to say what state it is in:\n{drawn}"
        );
        assert!(
            drawn.contains("100% of the plan"),
            "and the plan bar is still there:\n{drawn}"
        );
    }

    /// Not an assertion -- a viewer, so the panel can be read as drawn.
    #[test]
    #[ignore = "a viewer: cargo test -- --ignored --nocapture finished_screen"]
    fn the_finished_screen_as_drawn() {
        for line in render(&empty_transfer(), 100, 14).lines() {
            println!("|{line}");
        }
    }

    /// The panel says what it is, so its title being a filename and its
    /// contents a percentage is not a puzzle.
    #[test]
    fn the_per_file_bar_is_labelled() {
        let drawn = render(&empty_transfer(), 80, 14);
        assert!(drawn.contains("per-file progress"), "{drawn}");
    }
}
