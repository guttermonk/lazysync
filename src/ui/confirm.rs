//! The confirmation window.
//!
//! The screen this project exists for. Every row shows **both sides' size and
//! timestamp**, so "overwrite" is never an abstract word: you can see the 8.1
//! KB from this morning that is about to replace the 7.9 KB from Monday, and
//! the delta between them.
//!
//! Three rendering choices carry most of the weight:
//!
//! 1. **A newer destination is red.** Size and date in two columns is
//!    information; `DESTINATION IS NEWER` in red is a warning. Overwriting
//!    newer data with older is the one outcome of a sync that destroys work,
//!    and it must not look like the other rows.
//! 2. **Deletions sort above the skipped list.** A fold of two hundred
//!    identical files must never sit between you and the destructive part of
//!    a plan.
//! 3. **The totals recompute live.** Excluding a row with `space` updates the
//!    footer immediately, because a plan you can edit is one you will actually
//!    read.
//!
//! And three about saying what the numbers mean, all of which came from the
//! same report -- that a row of two sizes, two dates, `+437 B` and a fragment
//! reading `the destination` was unreadable without the source open:
//!
//! 4. **The columns are labelled, by pane rather than by role.** `local` and
//!    `remote`, because a bisync carries rows going both ways and
//!    source/destination would have one column mean two things. Which side is
//!    which is not recoverable from a size and a date, and the side you most
//!    need to identify is the one about to be overwritten.
//! 5. **Sections hold their rows visibly.** The fold marker sits in the
//!    gutter and the rows indent under the heading. It used to lead the title
//!    *inside* the name column, which pushed every heading two columns right
//!    of the files belonging to it -- so the rows read as standing outside
//!    their own section.
//! 6. **Nothing is cut without saying so.** A 24-column cell held an
//!    80-character sentence about what the destination could not preserve,
//!    and what reached the screen was its first fifteen characters, on every
//!    row. Backend limitations are now stated once above the plan (see
//!    `Plan::caveats`); what is genuinely per-row is marked and spelled out
//!    in full under the cursor; and anything still too wide ends in an
//!    ellipsis rather than stopping mid-word. `DELETED ONE SIDE, CHANGED THE
//!    OTHER` arriving as `DELETED ONE SIDE, CHANGE` is not a shortened
//!    warning, it is a calmer one.

use ratatui::{
    layout::{Constraint, Layout, Rect},
    style::{Modifier, Style},
    text::{Line, Span},
    widgets::{Block, Cell, Paragraph, Row as TableRow, Table, TableState, Wrap},
    Frame,
};

use super::{format_size, hint, shorten_path};
use crate::{
    app::App,
    config::{Palette, SyncMode},
    // `Action` is already the plan's action in this file, so the keymap's is
    // aliased rather than shadowing it.
    keys::{Action as KeyAction, Mode},
    sync::{
        plan::{Action, Plan, Resolution, Row, Section, Side},
        safety::DeletePolicy,
    },
};

/// A line of the window: a heading, or a row of the plan.
///
/// Flattened into one list so that one cursor can move over headings and rows
/// alike, and the table widget can scroll it.
pub enum Entry<'a> {
    Heading {
        section: Section,
        count: usize,
        folded: bool,
    },
    Row {
        index: usize,
        row: &'a Row,
    },
}

/// Build the display list from a plan and the set of folded sections.
pub fn entries<'a>(plan: &'a Plan, folded: &[Section]) -> Vec<Entry<'a>> {
    let mut out = Vec::new();

    for section in Section::ALL {
        let count = plan.count(section);

        // An empty section is still shown when it is one of the ones that
        // matter, so a missing "Delete" heading can never be mistaken for a
        // check that was not performed.
        let always = matches!(
            section,
            Section::Create | Section::Overwrite | Section::Delete
        );
        if count == 0 && !always {
            continue;
        }

        let is_folded = folded.contains(&section);
        out.push(Entry::Heading {
            section,
            count,
            folded: is_folded,
        });

        if is_folded {
            continue;
        }

        for (index, row) in plan.rows.iter().enumerate() {
            // Directory creations are not listed: nothing to decide, and a
            // list padded with mkdir rows is one nobody reads. The footer
            // says how many there are. Skipped-identical rows *are* listed --
            // that section exists to show them.
            if row.action.section() == section && row.action != Action::CreateDir {
                out.push(Entry::Row { index, row });
            }
        }
    }

    out
}

/// Which plan row the cursor is on, if it is on a row at all.
pub fn row_at(entries: &[Entry<'_>], cursor: usize) -> Option<usize> {
    match entries.get(cursor) {
        Some(Entry::Row { index, .. }) => Some(*index),
        _ => None,
    }
}

/// Where a given plan row sits in the display list.
///
/// The inverse of [`row_at`], and the reason it exists is forcing: a row
/// promoted out of the skipped list changes section, so the line it was on
/// now belongs to a different file. The cursor is moved to follow it rather
/// than left pointing at whatever took its place.
///
/// `None` when the row is not displayed at all -- a folded section, or a
/// directory creation, neither of which gets a line.
pub fn line_of_row(entries: &[Entry<'_>], row: usize) -> Option<usize> {
    entries
        .iter()
        .position(|entry| matches!(entry, Entry::Row { index, .. } if *index == row))
}

/// The section the cursor is in, for folding.
pub fn section_at(entries: &[Entry<'_>], cursor: usize) -> Option<Section> {
    match entries.get(cursor) {
        Some(Entry::Heading { section, .. }) => Some(*section),
        Some(Entry::Row { row, .. }) => Some(row.action.section()),
        None => None,
    }
}

pub fn draw(
    frame: &mut Frame<'_>,
    app: &App,
    plan: &Plan,
    cursor: usize,
    folded: &[Section],
    area: Rect,
    hits: &mut super::HitMap,
) {
    let palette = &app.palette;
    let policy = DeletePolicy::from_config(&app.config.safety);
    let mode = app.plan_mode();

    // The header grows by a line for each thing the destination cannot carry
    // over. They are properties of the backend, so there are at most two and
    // usually none -- which is why this is a variable height rather than a
    // reserved row sitting empty on every other plan.
    let caveats = plan.caveats.len().min(2) as u16;

    // The footer holds the totals and the key hints always, plus a line each
    // for an unreadable directory, a first bisync, and whatever the row under
    // the cursor has to say. Sized to what is there rather than to the worst
    // case, so an ordinary plan does not carry three blank rows.
    let list = entries(plan, folded);
    let selected = selected_row(&list, cursor);

    // Two lines for a row carrying a caveat: the longest of them is a hundred
    // characters and wraps on any ordinary terminal. Reserved rather than
    // discovered, because the footer wraps -- so a line that needs a second
    // one and is not given it does not get cut, it pushes the key hints off
    // the bottom of the window.
    let detail_lines = match selected {
        None => 0,
        Some(row) if row.caveat.is_some() => 2,
        Some(_) => 1,
    };

    let footer_lines =
        2 + u16::from(!plan.unreadable.is_empty()) + u16::from(plan.first_run) + detail_lines;

    let [header, body, footer] = Layout::vertical([
        Constraint::Length(2 + caveats),
        Constraint::Min(5),
        Constraint::Length(footer_lines),
    ])
    .areas(area);

    // The key that does delete, for a mode that does not. Named from the
    // keymap rather than written out, like every other key on screen.
    let mirrors =
        hint::key_for(app.keymaps.get(Mode::Browser), KeyAction::SyncMirror).unwrap_or_default();

    draw_header(frame, plan, mode, &mirrors, &policy, palette, header);

    let block = Block::bordered().border_style(Style::default().fg(
        // A plan containing deletions gets a warning-coloured frame, so the
        // destructive case is distinguishable before you read a word of it.
        if plan.totals().deletes > 0 || plan.totals().clobbers_newer > 0 {
            palette.warn
        } else {
            palette.border_focused
        },
    ));
    let inner = block.inner(body);
    frame.render_widget(block, body);

    // How to open a folded section, named from the live keymap. This said
    // `zo` as a literal, which is wrong for anybody who rebound it -- the one
    // mistake `super::hint` exists to prevent, sitting on a heading that is
    // otherwise the only thing telling you the section can be opened at all.
    let unfold = hint::key_for(app.keymaps.get(Mode::Confirm), KeyAction::UnfoldSection)
        .map(|key| format!("{key} to open"))
        .unwrap_or_default();

    // What a `Delete (0)` means under a mode that cannot delete. It is the
    // place somebody goes to check whether a deletion was noticed, and a bare
    // zero there answers "no deletions were needed" to a question that was
    // "were deletions considered at all".
    let no_deletions = if mode.deletes() {
        String::new()
    } else {
        format!("never in a {}", mode.label())
    };

    let rows: Vec<TableRow<'_>> = list
        .iter()
        .map(|entry| match entry {
            Entry::Heading {
                section,
                count,
                folded,
            } => {
                let note = if *section == Section::Delete {
                    no_deletions.as_str()
                } else {
                    ""
                };
                heading_row(*section, *count, *folded, &unfold, note, palette)
            }
            Entry::Row { row, .. } => plan_row(row, palette, inner.width),
        })
        .collect();

    let table = Table::new(rows, COLUMNS)
        .header(header_row(palette))
        .row_highlight_style(palette.cursor_style());

    let mut state =
        TableState::default().with_selected(Some(cursor.min(list.len().saturating_sub(1))));
    frame.render_stateful_widget(table, inner, &mut state);

    // Headings and rows alike: both are entries of the same flattened list,
    // which is what the cursor moves over and what a click selects.
    //
    // Offset by the header, which the table draws on the first line of
    // `inner` and which belongs to no entry. Without this every click in the
    // window lands one row above what was clicked.
    let body_rows = Rect {
        y: inner.y.saturating_add(1),
        height: inner.height.saturating_sub(1),
        ..inner
    };
    hits.rows(
        body_rows,
        state.offset(),
        list.len(),
        super::Target::PlanEntry,
    );

    draw_footer(frame, app, plan, selected, palette, footer);
}

/// The column widths, shared by the rows and the header that labels them.
const COLUMNS: [Constraint; 5] = [
    // The gutter: a section's fold marker, or a row's exclusion dash. The
    // action glyph lives with the filename instead, so that a row reads as one
    // thing indented under its heading rather than as a mark in the margin
    // with a name somewhere off to the right.
    Constraint::Length(2),
    Constraint::Min(20), // heading, or the indented glyph and path
    // 26 = 8 for the size, two spaces, 16 for "YYYY-MM-DD HH:MM". Anything
    // narrower truncates the time to "2026-10-24 1", which defeats the point
    // of showing both sides' timestamps at all.
    Constraint::Length(26), // the local pane's size and time
    Constraint::Length(26), // the remote pane's size and time
    Constraint::Length(24), // what changes, and by how much
];

/// How far a row's contents sit inside its section heading.
const INDENT: &str = "  ";

/// The width of the rightmost column, which several things compete for.
const CHANGE_WIDTH: usize = 24;

/// Cut `text` to `width`, marking that it was cut.
///
/// Silent truncation is the failure this exists to prevent. `DELETED ONE
/// SIDE, CHANGED THE OTHER` arrived in a 24-column cell as `DELETED ONE SIDE,
/// CHANGE`, which is not a shortened warning -- it is a different and calmer
/// one, on the rows where being wrong costs the most. An ellipsis at least
/// says there is more, and the footer says what.
fn fit(text: &str, width: usize) -> String {
    if text.chars().count() <= width {
        return text.to_string();
    }

    let kept: String = text.chars().take(width.saturating_sub(1)).collect();
    format!("{kept}\u{2026}")
}

/// The column labels.
///
/// Two unlabelled size-and-date columns are a puzzle: which side is which is
/// not recoverable from the values, and the one that matters -- the one about
/// to be overwritten -- is the one you most need to identify. They are named
/// by *pane* rather than by role, because a bisync has rows going both ways
/// and "source"/"destination" would mean different things on different lines.
fn header_row<'a>(palette: &Palette) -> TableRow<'a> {
    let style = Style::default().fg(palette.dim);

    TableRow::new(vec![
        Cell::from(""),
        Cell::from(Line::from(Span::styled("file", style))),
        Cell::from(Line::from(Span::styled("local", style))),
        Cell::from(Line::from(Span::styled("remote", style))),
        Cell::from(Line::from(Span::styled("change", style))),
    ])
}

/// The plan row under the cursor, if the cursor is on one rather than on a
/// heading.
fn selected_row<'a>(list: &[Entry<'a>], cursor: usize) -> Option<&'a Row> {
    match list.get(cursor) {
        Some(Entry::Row { row, .. }) => Some(row),
        _ => None,
    }
}

fn draw_header(
    frame: &mut Frame<'_>,
    plan: &Plan,
    mode: SyncMode,
    mirrors: &str,
    policy: &DeletePolicy,
    palette: &Palette,
    area: Rect,
) {
    let width = (area.width as usize).saturating_sub(30) / 2;

    // The mode, not the word "Sync". Both of them sync; the question the
    // header has to answer first is *which one is this*, because a push and a
    // mirror produce windows that look identical when neither has a deletion
    // in it -- and only one of them was ever going to have one. Reported
    // exactly that way: six files deleted locally, a push planned, and the
    // conclusion that the planner had not noticed.
    let title = {
        let label = mode.label();
        let mut chars = label.chars();
        match chars.next() {
            Some(first) => format!(" {}{}  ", first.to_uppercase(), chars.as_str()),
            None => " Sync  ".to_string(),
        }
    };

    let mut lines = vec![
        Line::from(vec![
            Span::styled(
                title,
                Style::default()
                    .fg(if mode.deletes() {
                        palette.warn
                    } else {
                        palette.accent
                    })
                    .add_modifier(Modifier::BOLD),
            ),
            Span::styled(
                shorten_path(&plan.source_root.display().to_string(), width),
                Style::default().fg(palette.fg),
            ),
            // A two-way arrow for a bisync. "local -> remote" would be a
            // false description of a plan whose rows go both ways, and the
            // header is the first thing read.
            Span::styled(
                if plan.bidirectional {
                    "  \u{21c4}  "
                } else {
                    "  \u{2192}  "
                },
                Style::default().fg(palette.accent),
            ),
            Span::styled(
                shorten_path(&plan.dest_root.display().to_string(), width),
                Style::default().fg(palette.fg),
            ),
        ]),
        Line::from(vec![
            Span::styled(
                format!(
                    " compare: {}  tolerance: {}s  ",
                    plan.method.describe(),
                    plan.tolerance_secs
                ),
                Style::default().fg(palette.dim),
            ),
            // A scoped plan has to say so. Four rows from four marked files
            // look identical to four rows from a directory of four changed
            // files, and only one of those licenses the conclusion that
            // everything else is up to date -- in the other, nothing else
            // was compared at all.
            Span::styled(
                match plan.scoped_to {
                    Some(1) => " 1 marked item only  ".to_string(),
                    Some(n) => format!(" {n} marked items only  "),
                    None => String::new(),
                },
                Style::default()
                    .fg(palette.accent)
                    .add_modifier(Modifier::BOLD),
            ),
            // **Both numbers, always, once any pattern is configured.**
            // "Nothing was protected" and "nothing is protecting this" are
            // different facts and would otherwise look identical -- a clean
            // run and a config that never loaded produce the same silence,
            // which is the failure mode a protect list exists to avoid
            // wearing a different hat.
            Span::styled(
                match (plan.protect_patterns, plan.protected) {
                    (0, _) => String::new(),
                    // An override is the one thing in this header somebody
                    // *chose*, so it is said in the same breath as the rail
                    // it was chosen against rather than left to the gutter.
                    (p, n) if plan.overridden > 0 => format!(
                        " protected: {p} pattern{}, {n} matched, {} overridden  ",
                        if p == 1 { "" } else { "s" },
                        plan.overridden
                    ),
                    (1, n) => format!(" protected: 1 pattern, {n} matched  "),
                    (p, n) => format!(" protected: {p} patterns, {n} matched  "),
                },
                Style::default().fg(if plan.overridden > 0 {
                    palette.danger
                } else if plan.protected > 0 {
                    palette.warn
                } else {
                    palette.dim
                }),
            ),
            // Said out loud, because agreeing to "delete" when it means
            // "moved aside" and when it means "gone" are different decisions.
            //
            // And only where it can happen. On a push this line used to
            // announce where deletions go, under a plan that has no way to
            // produce one -- which reads as a promise that deletions were
            // considered.
            Span::styled(
                if mode.deletes() {
                    policy.describe().to_string()
                } else if mirrors.is_empty() {
                    format!("a {} never deletes", mode.label())
                } else {
                    // The key that does, because "this one does not delete"
                    // leaves somebody who wanted a deletion with nowhere to
                    // go. From the keymap, like every other key named on
                    // screen.
                    format!("a {} never deletes -- {mirrors} mirrors", mode.label())
                },
                Style::default().fg(
                    if mode.deletes() && matches!(policy, DeletePolicy::Remove) {
                        palette.warn
                    } else {
                        palette.dim
                    },
                ),
            ),
        ]),
    ];

    // What the destination cannot carry over, once, under the line that says
    // how the comparison was made -- which is the other fact about *how* this
    // plan was arrived at rather than about any file in it.
    lines.extend(plan.caveats.iter().take(2).map(|caveat| {
        Line::from(Span::styled(
            format!(" {caveat}"),
            Style::default().fg(palette.warn),
        ))
    }));

    frame.render_widget(Paragraph::new(lines), area);
}

fn heading_row<'a>(
    section: Section,
    count: usize,
    folded: bool,
    unfold: &str,
    note: &str,
    palette: &Palette,
) -> TableRow<'a> {
    let color = match section {
        // Conflicts are the same red as deletions, because that is what they
        // can cost: a decision made carelessly here discards one side's work.
        Section::Delete | Section::Conflict => palette.danger,
        Section::Overwrite => palette.warn,
        Section::Create => palette.ok,
        Section::Skipped => palette.dim,
    };

    let marker = if folded { "\u{25b8}" } else { "\u{25be}" };

    TableRow::new(vec![
        // The fold marker goes in the gutter, not in front of the title. It
        // used to lead the title *inside* the name column, which pushed every
        // heading two columns right of the rows belonging to it -- so the
        // files read as standing outside their own section rather than under
        // it.
        Cell::from(Line::from(Span::styled(marker, Style::default().fg(color)))),
        Cell::from(Line::from(Span::styled(
            format!("{} ({count})", section.title()),
            Style::default().fg(color).add_modifier(Modifier::BOLD),
        ))),
        Cell::from(""),
        Cell::from(""),
        // The margin carries whichever of the two applies. A note explaining
        // the count goes here rather than beside the title, where the name
        // column is 30-odd characters and would cut it -- and a heading that
        // says "a push never d" is worse than one that says nothing. The
        // sentence it abbreviates is in the header, which has the width for
        // it.
        Cell::from(Line::from(Span::styled(
            match (folded, note.is_empty()) {
                (true, _) => unfold.to_string(),
                (false, false) => fit(note, CHANGE_WIDTH),
                (false, true) => String::new(),
            },
            Style::default().fg(palette.dim),
        ))),
    ])
}

fn plan_row<'a>(row: &Row, palette: &Palette, width: u16) -> TableRow<'a> {
    // Red for the one case that destroys work, whatever else the row says.
    let danger = row.clobbers_newer();

    let glyph_color = match row.action {
        Action::Delete => palette.danger,
        Action::Overwrite if danger => palette.danger,
        Action::Overwrite => palette.warn,
        Action::Create | Action::CreateDir => palette.ok,
        Action::Skip => palette.dim,
        // An undecided conflict is the thing stopping the plan, so it stays
        // red until it is settled; once settled it is an ordinary overwrite.
        Action::Conflict if row.is_undecided() => palette.danger,
        Action::Conflict => palette.warn,
    };

    // Direction is in the glyph: an arrow down means the thing replacing is
    // the older of the two.
    let glyph = if danger {
        "\u{2193}"
    } else if matches!(row.action, Action::Conflict) {
        // Once resolved, show which way it will move -- the arrow is the only
        // thing on the row that distinguishes keep-local from keep-remote at a
        // glance.
        match row.resolution {
            Some(Resolution::KeepLocal) => "\u{2192}",
            Some(Resolution::KeepRemote) => "\u{2190}",
            Some(Resolution::KeepBoth) => "\u{2194}",
            Some(Resolution::Skip) => "\u{00b7}",
            _ => row.action.glyph(),
        }
    } else {
        row.action.glyph()
    };

    // `!` rather than another dash: a protected row is excluded *and* cannot
    // be included, and those two have to look different or the keystroke
    // that refuses looks broken.
    //
    // `P` for an overridden one, which is the opposite case and the most
    // consequential row the window can show: a file the config says never to
    // write, about to be written. It names the key that did it, and it is a
    // letter rather than another symbol so that it survives a terminal where
    // the two warning colours look alike.
    let marker = if row.overridden {
        "P"
    } else if row.protected.is_some() {
        "!"
    } else if row.included {
        ""
    } else {
        "\u{2500}"
    };

    // The fixed columns, ratatui's one-column gap between each of the five,
    // and the indent and glyph that now sit in front of the path:
    // 2 + 26 + 26 + 24 + 4 + 2 + 2.
    let path_width = (width as usize).saturating_sub(86).max(12);
    let path_style = if !row.included {
        Style::default()
            .fg(palette.ghost)
            .add_modifier(Modifier::CROSSED_OUT)
    } else if danger {
        Style::default()
            .fg(palette.danger)
            .add_modifier(Modifier::BOLD)
    } else {
        Style::default().fg(palette.fg)
    };

    let mut cells = vec![
        // The gutter carries only whether the row is in the plan. An excluded
        // row is already ghosted and struck through; the dash is what makes
        // that legible in a theme where the two greys are close.
        Cell::from(Line::from(Span::styled(
            marker,
            Style::default().fg(if row.overridden {
                palette.danger
            } else if row.protected.is_some() {
                palette.warn
            } else {
                palette.dim
            }),
        ))),
        // Glyph and path together, indented under the heading: the direction
        // belongs to the file, so it reads with the name rather than from the
        // far margin.
        Cell::from(Line::from(vec![
            Span::raw(INDENT),
            Span::styled(glyph, Style::default().fg(glyph_color)),
            Span::raw(" "),
            Span::styled(
                shorten_path(&row.path.display().to_string(), path_width),
                path_style,
            ),
        ])),
        // By *pane*, not by role. The columns are "local" and "remote", and a
        // bisync plan has rows pointing both ways -- rendering `source` then
        // `dest` would put the remote file in the left-hand column for every
        // row that happens to be pulling, so the two columns would mean
        // different things on different lines.
        Cell::from(side(row.side_of(0), palette, row.included)),
        Cell::from(side(row.side_of(1), palette, row.included)),
    ];

    // The rightmost column: why, and by how much. The caveat mark is reserved
    // for out of the budget rather than appended over it, so the one thing on
    // the row that says "there is more to read" is not itself cut off.
    let budget = CHANGE_WIDTH - if row.caveat.is_some() { 2 } else { 0 };
    let mut detail = Vec::new();
    if let Some(resolution) = row.resolution {
        // A conflict shows its decision, or the lack of one. The reason it is
        // a conflict is already in the row's glyph and section; what the user
        // needs here is what they have chosen.
        let (text, color) = match resolution {
            Resolution::Pending => (
                format!("{} \u{2014} L/R/B/X", row.reason.describe()),
                palette.danger,
            ),
            settled => (settled.label().to_string(), palette.ok),
        };
        detail.push(Span::styled(
            fit(&text, budget),
            Style::default().fg(color).add_modifier(Modifier::BOLD),
        ));
    } else if danger {
        detail.push(Span::styled(
            fit(row.reason.describe(), budget),
            Style::default()
                .fg(palette.danger)
                .add_modifier(Modifier::BOLD),
        ));
    } else if row.is_forced() {
        // A forced row would otherwise show the *reason it was skipped* in
        // the change column -- "same size, times not kept" against a file
        // about to be overwritten, which reads as a contradiction rather than
        // as the explanation it is. The word that resolves it goes here; the
        // reason itself is still under the cursor in the footer.
        detail.push(Span::styled(
            fit("forced", budget),
            Style::default()
                .fg(palette.warn)
                .add_modifier(Modifier::BOLD),
        ));
    } else {
        let delta = row.size_delta();
        if delta != 0 && matches!(row.action, Action::Create | Action::Overwrite) {
            detail.push(Span::styled(
                format!(
                    "{}{}",
                    if delta > 0 { "+" } else { "-" },
                    format_size(delta.unsigned_abs() as u64)
                ),
                Style::default().fg(if delta < 0 {
                    // Shrinking is not wrong, but it is worth noticing.
                    palette.warn
                } else {
                    palette.dim
                }),
            ));
        } else {
            detail.push(Span::styled(
                fit(row.reason.describe(), budget),
                Style::default().fg(palette.dim),
            ));
        }
    }

    // A caveat gets a mark here and its sentence in the footer, under the
    // cursor. There is no width at which "the destination is a symlink;
    // writing through it could modify a file outside the sync root" fits in a
    // column beside a size and two dates, and a quarter of it is worse than a
    // pointer to the whole.
    if row.caveat.is_some() {
        detail.push(Span::styled(" \u{26a0}", Style::default().fg(palette.warn)));
    }

    cells.push(Cell::from(Line::from(detail)));
    TableRow::new(cells)
}

/// One side's size and time, or a dash where there is nothing.
fn side<'a>(value: Option<Side>, palette: &Palette, included: bool) -> Line<'a> {
    let color = if included { palette.dim } else { palette.ghost };

    match value {
        Some(side) => {
            let time = side.mtime.map_or_else(
                // A dash, never a fabricated date: on S3 there is no mtime,
                // and 1970 would read as a real timestamp.
                || "\u{2014}".to_string(),
                super::format_time,
            );
            Line::from(Span::styled(
                format!("{:>8}  {time}", format_size(side.size)),
                Style::default().fg(color),
            ))
        }
        None => Line::from(Span::styled(
            "       \u{2014}",
            Style::default().fg(palette.ghost),
        )),
    }
}

fn draw_footer(
    frame: &mut Frame<'_>,
    app: &App,
    plan: &Plan,
    selected: Option<&Row>,
    palette: &Palette,
    area: Rect,
) {
    let totals = plan.totals();
    let mut lines = Vec::new();

    // A refusal takes the whole footer: it is the only thing that matters.
    if let Some(refusal) = &plan.refusal {
        lines.push(Line::from(Span::styled(
            format!(" {refusal}"),
            Style::default()
                .fg(palette.danger)
                .add_modifier(Modifier::BOLD),
        )));
    } else {
        let mut parts = vec![Span::styled(
            format!(" {} ops", totals.operations()),
            Style::default().fg(palette.fg).add_modifier(Modifier::BOLD),
        )];

        if totals.bytes_out > 0 {
            // "to send", for the same reason as the deletions below: this is
            // what the plan would move, not what has moved.
            parts.push(Span::styled(
                format!(" \u{b7} {} to send", format_size(totals.bytes_out)),
                Style::default().fg(palette.dim),
            ));
        }
        if totals.deletes > 0 {
            // **Future tense.** Nothing in this window has happened: it is
            // the dry run, and `y` is what makes any of it true. "150
            // deleted" under a list of files that are all still there reads
            // as a report of something already done -- which, on the one
            // section of the window that removes data, is the worst available
            // misreading.
            parts.push(Span::styled(
                format!(
                    " \u{b7} {} to delete ({})",
                    totals.deletes,
                    format_size(totals.bytes_deleted)
                ),
                Style::default().fg(palette.danger),
            ));
        }
        if totals.directories > 0 {
            parts.push(Span::styled(
                format!(" \u{b7} {} dirs", totals.directories),
                Style::default().fg(palette.dim),
            ));
        }
        if totals.skipped > 0 {
            parts.push(Span::styled(
                format!(" \u{b7} {} unchanged", totals.skipped),
                Style::default().fg(palette.dim),
            ));
        }
        if totals.conflicts > 0 {
            parts.push(Span::styled(
                format!(" \u{b7} {} conflict(s)", totals.conflicts),
                Style::default().fg(palette.danger),
            ));
        }
        if totals.undecided > 0 {
            // The reason `y` will not work, said where the eye already is.
            parts.push(Span::styled(
                format!(" \u{b7} {} UNDECIDED", totals.undecided),
                Style::default()
                    .fg(palette.danger)
                    .add_modifier(Modifier::BOLD),
            ));
        }
        if totals.clobbers_newer > 0 {
            parts.push(Span::styled(
                format!(
                    " \u{b7} {} would overwrite NEWER data",
                    totals.clobbers_newer
                ),
                Style::default()
                    .fg(palette.danger)
                    .add_modifier(Modifier::BOLD),
            ));
        }

        lines.push(Line::from(parts));
    }

    // Directories that could not be read. Shown here rather than as rows,
    // because they are not things to include or exclude -- they are gaps in
    // what the plan could see, and a gap you do not know about is the
    // dangerous kind.
    if !plan.unreadable.is_empty() {
        let first = &plan.unreadable[0];
        lines.push(Line::from(Span::styled(
            format!(
                " {} unreadable: {} ({}){}",
                plan.unreadable.len(),
                first.0.display(),
                first.1,
                if plan.unreadable.len() > 1 {
                    ", ..."
                } else {
                    ""
                }
            ),
            Style::default().fg(palette.warn),
        )));
    }

    // A first bisync behaves differently, and the difference is a safety
    // property rather than a detail: with no snapshot there is no evidence
    // that anything was deleted rather than created, so nothing is.
    if plan.first_run {
        lines.push(Line::from(Span::styled(
            " first sync of this pair: nothing will be deleted, since a file on one side only              is as likely to be new as removed",
            Style::default().fg(palette.warn),
        )));
    }

    // Whatever the row under the cursor has to say that will not fit in 24
    // columns. Some of these run to a hundred characters -- "the destination
    // is a symlink; writing through it could modify a file outside the sync
    // root" is a reason to leave a row alone, and in the column it arrived as
    // "the destination is a sy". A row is a summary; this is where the
    // sentence is allowed to finish.
    //
    // The reason comes too, even when it did fit. A line that appears only
    // for the unusual rows is one you do not learn to look at, and the whole
    // complaint this answers was not knowing what the columns were saying.
    if let Some(row) = selected {
        let mut detail = Vec::new();

        // A forced row says so before it says anything else. What follows is
        // the reason it was going to be skipped, which is the fact the user
        // overrode and the one worth keeping in front of them.
        if row.is_forced() {
            detail.push(Span::styled(
                " forced",
                Style::default()
                    .fg(palette.warn)
                    .add_modifier(Modifier::BOLD),
            ));
        }

        detail.push(Span::styled(
            format!(
                "{}{}",
                if row.is_forced() { " \u{2014} " } else { " " },
                row.reason.describe()
            ),
            Style::default().fg(if row.clobbers_newer() {
                palette.danger
            } else {
                palette.dim
            }),
        ));

        if let Some(caveat) = row.caveat {
            detail.push(Span::styled(
                format!(" \u{2014} {caveat}"),
                Style::default().fg(palette.warn),
            ));
        }

        lines.push(Line::from(detail));
    }

    // The resolution keys are offered only when there is something to
    // resolve. A footer listing four keys that do nothing is a footer nobody
    // reads the useful half of.
    //
    // Built from the keymap, which on this screen is not a nicety. The
    // literal this replaced said `n cancel`, and a user who had rebound
    // `Cancel` to `esc`/`q` -- leaving `n` as `ParentDir` -- was being told
    // that the way out of a window about to overwrite their files was a key
    // that does not take it.
    let keymap = app.keymaps.get(Mode::Confirm);

    // What `space` does depends on the row it is pressed on, so the hint
    // follows the cursor. On an identical row there is nothing to include or
    // exclude -- the row does nothing either way -- and a footer offering
    // "include/exclude" there is advertising a key press with no effect,
    // which is exactly how the skipped list came to look like a dead end.
    let toggle = match selected {
        Some(row) if row.action == Action::Skip => "send anyway",
        Some(row) if row.is_forced() => "back to skipped",
        _ => "include/exclude",
    };

    let keys = if totals.conflicts > 0 {
        hint::line(
            keymap,
            &[
                (KeyAction::Apply, "apply"),
                (KeyAction::Cancel, "cancel"),
                (KeyAction::ToggleRow, toggle),
                (KeyAction::ResolveKeepLocal, "keep local"),
                (KeyAction::ResolveKeepRemote, "keep remote"),
                (KeyAction::ResolveKeepBoth, "keep both"),
                (KeyAction::ResolveSkip, "leave alone"),
                (KeyAction::Help, "help"),
            ],
        )
    } else {
        hint::line(
            keymap,
            &[
                (KeyAction::Apply, "apply"),
                (KeyAction::Cancel, "cancel"),
                (KeyAction::ToggleRow, toggle),
                (KeyAction::AllRows, "all"),
                (KeyAction::InvertRows, "invert"),
                (KeyAction::OnlyRow, "only"),
                (KeyAction::FoldSection, "fold"),
                (KeyAction::UnfoldSection, "unfold"),
                (KeyAction::Help, "help"),
            ],
        )
    };
    lines.push(Line::from(Span::styled(
        keys,
        Style::default().fg(palette.dim),
    )));
    frame.render_widget(Paragraph::new(lines).wrap(Wrap { trim: false }), area);
}

#[cfg(test)]
mod tests {
    use std::path::{Path, PathBuf};

    use super::*;
    use crate::{
        sync::{
            compare::{Method, Reason},
            plan,
        },
        vfs::{Entry as VfsEntry, EntryKind},
    };

    pub(super) fn entry(size: u64, epoch: Option<i64>) -> VfsEntry {
        use chrono::TimeZone;
        VfsEntry {
            name: "f".into(),
            kind: EntryKind::File,
            size,
            mtime: epoch.map(|s| chrono::Utc.timestamp_opt(s, 0).unwrap()),
            mode: None,
            symlink_target: None,
            symlink_to_dir: false,
        }
    }

    fn sample() -> Plan {
        let mut p = Plan {
            rows: vec![
                plan::create_row("new.txt".into(), &entry(100, Some(1)), Method::SizeMtime, 1),
                plan::compare_row(
                    "changed.txt".into(),
                    &entry(200, Some(2000)),
                    &entry(150, Some(1000)),
                    Reason::SizeDiffers,
                    Method::SizeMtime,
                    1,
                ),
                plan::compare_row(
                    "danger.txt".into(),
                    &entry(50, Some(1000)),
                    &entry(50, Some(9000)),
                    Reason::DestinationNewer,
                    Method::SizeMtime,
                    1,
                ),
                plan::delete_row("gone.txt".into(), &entry(30, Some(1)), Method::SizeMtime, 1),
                plan::compare_row(
                    "same.txt".into(),
                    &entry(10, Some(1)),
                    &entry(10, Some(1)),
                    Reason::SameSizeAndTime,
                    Method::SizeMtime,
                    1,
                ),
            ],
            ..Plan::default()
        };
        p.sort();
        p
    }

    #[test]
    fn the_display_list_has_a_heading_per_section() {
        let plan = sample();
        let list = entries(&plan, &[]);

        let headings: Vec<Section> = list
            .iter()
            .filter_map(|e| match e {
                Entry::Heading { section, .. } => Some(*section),
                _ => None,
            })
            .collect();

        assert_eq!(
            headings,
            vec![
                Section::Create,
                Section::Overwrite,
                Section::Delete,
                Section::Skipped
            ],
            "deletions must appear above the skipped list, never below a fold of it"
        );
    }

    /// An empty Delete heading still shows, so its absence can never be read
    /// as "the planner did not look".
    #[test]
    fn the_destructive_sections_are_shown_even_when_empty() {
        let mut plan = Plan {
            rows: vec![plan::create_row(
                "a".into(),
                &entry(1, Some(1)),
                Method::SizeMtime,
                1,
            )],
            ..Plan::default()
        };
        plan.sort();

        let list = entries(&plan, &[]);
        let headings: Vec<Section> = list
            .iter()
            .filter_map(|e| match e {
                Entry::Heading { section, .. } => Some(*section),
                _ => None,
            })
            .collect();

        assert!(headings.contains(&Section::Delete));
        assert!(headings.contains(&Section::Overwrite));
        assert!(
            !headings.contains(&Section::Skipped),
            "an empty skipped list is just noise"
        );
    }

    #[test]
    fn folding_a_section_hides_its_rows_but_keeps_the_heading() {
        let plan = sample();

        let open = entries(&plan, &[]);
        let folded = entries(&plan, &[Section::Skipped]);

        assert!(folded.len() < open.len());
        assert!(folded.iter().any(|e| matches!(
            e,
            Entry::Heading {
                section: Section::Skipped,
                folded: true,
                ..
            }
        )));
        assert!(!folded.iter().any(|e| match e {
            Entry::Row { row, .. } => row.action == Action::Skip,
            _ => false,
        }));
    }

    #[test]
    fn the_cursor_maps_to_the_right_plan_row() {
        let plan = sample();
        let list = entries(&plan, &[]);

        // Position 0 is the Create heading, so it is not a row.
        assert_eq!(row_at(&list, 0), None);
        assert_eq!(section_at(&list, 0), Some(Section::Create));

        // Position 1 is the first create.
        let index = row_at(&list, 1).expect("a row");
        assert_eq!(plan.rows[index].path, PathBuf::from("new.txt"));
        assert_eq!(section_at(&list, 1), Some(Section::Create));
    }

    #[test]
    fn a_cursor_past_the_end_maps_to_nothing() {
        let plan = sample();
        let list = entries(&plan, &[]);
        assert_eq!(row_at(&list, 9999), None);
        assert_eq!(section_at(&list, 9999), None);
    }

    /// Every row must render without panicking at a realistic width,
    /// including the dangerous, excluded and caveat paths.
    /// The whole window, as text, so the layout can be asserted rather than
    /// described.
    pub(super) fn render(plan: &Plan, cursor: usize, width: u16, height: u16) -> Vec<String> {
        render_as(plan, SyncMode::Push, cursor, width, height)
    }

    /// The window as drawn for a given mode, which decides what it says about
    /// deletions.
    fn render_as(
        plan: &Plan,
        mode: SyncMode,
        cursor: usize,
        width: u16,
        height: u16,
    ) -> Vec<String> {
        use ratatui::{backend::TestBackend, Terminal};

        let dir = tempfile::tempdir().unwrap();
        let here = dir.path().to_path_buf();
        let mut app =
            crate::app::App::new(crate::config::Config::default(), here.clone(), here).unwrap();
        app.plan_mode = mode;

        let mut terminal = Terminal::new(TestBackend::new(width, height)).unwrap();
        let mut hits = super::super::HitMap::default();
        terminal
            .draw(|frame| {
                draw(frame, &app, plan, cursor, &[], frame.area(), &mut hits);
            })
            .unwrap();
        app.status.clear();

        let buffer = terminal.backend().buffer().clone();
        (0..buffer.area.height)
            .map(|y| {
                (0..buffer.area.width)
                    .map(|x| buffer[(x, y)].symbol())
                    .collect::<String>()
                    .trim_end()
                    .to_string()
            })
            .collect()
    }

    /// What the window looks like, printed for a human to read.
    ///
    /// Not an assertion -- the assertions below pin the parts that matter.
    /// This is here because a layout argued about in prose is a layout nobody
    /// can check.
    #[test]
    #[ignore = "a viewer, not a test: cargo test -- --ignored --nocapture plan_window"]
    fn the_plan_window_as_drawn() {
        let mut plan = sample();
        plan.caveats
            .push("the remote cannot set timestamps, so the next sync will see these as changed");
        plan.rows[2].caveat = Some(
            "the destination is a symlink; writing through it could modify a file outside the \
             sync root. Not transferred",
        );

        // On the row with something to say, which is where the footer line
        // earns its place.
        for line in render(&plan, 4, 110, 18) {
            println!("|{line}");
        }
    }

    /// A forced row says so, in the column and under the cursor.
    ///
    /// Without the word it reads as a contradiction: a file sitting under
    /// "Overwrite" with `same size and time` beside it looks like the window
    /// disagreeing with itself rather than reporting an override.
    #[test]
    fn a_forced_row_is_labelled_as_one() {
        let mut plan = sample();
        let index = plan
            .rows
            .iter()
            .position(|row| row.action == Action::Skip)
            .expect("the sample has an identical file");
        assert!(plan.force(index));

        let line = line_of_row(&entries(&plan, &[]), index).expect("the row is displayed");
        let drawn = render(&plan, line, 110, 18);

        let row = drawn
            .iter()
            .find(|drawn| drawn.contains("same.txt"))
            .expect("the forced row is on screen");
        assert!(row.contains("forced"), "{row:?}");

        // And the footer still carries the reason it was going to be skipped,
        // which is the fact being overridden.
        let footer = drawn.join("\n");
        assert!(
            footer.contains("forced \u{2014} same size and time"),
            "{footer}"
        );
    }

    /// **The window has to say which mode built it.**
    ///
    /// Reported as a planner that missed six deleted files. It had not: the
    /// mode was a push, which never deletes, and nothing on screen said so.
    /// A push and a mirror that found nothing to remove produced windows that
    /// read identically -- `Delete (0)`, and a header announcing where
    /// deletions would go.
    #[test]
    fn a_push_says_that_it_never_deletes() {
        let drawn = render_as(&sample(), SyncMode::Push, 0, 110, 18).join("\n");

        assert!(
            drawn.contains("Push"),
            "the first word names the mode: {drawn}"
        );
        assert!(
            drawn.contains("push never deletes"),
            "and the header says what that means: {drawn}"
        );

        // The count is explained where it is read -- in the margin, which has
        // the width for a short form. The sentence is in the header.
        let heading = drawn
            .lines()
            .find(|line| line.contains("Delete ("))
            .expect("the delete heading");
        assert!(
            heading.contains("never in a push"),
            "the count has to be explained where it is read: {heading:?}"
        );
        assert!(
            !heading.contains('\u{2026}'),
            "and must not be cut to fit: {heading:?}"
        );
        assert!(
            drawn.contains("mirrors"),
            "and the key that does delete is named: {drawn}"
        );

        // The policy belongs to a plan that can act on it, and not here.
        assert!(
            !drawn.contains("lazysync-backup"),
            "a push must not advertise where its deletions go: {drawn}"
        );
    }

    /// A mirror still says where its deletions go, which is the decision that
    /// line exists for.
    #[test]
    fn a_mirror_still_names_its_delete_policy() {
        let drawn = render_as(&sample(), SyncMode::MirrorPush, 0, 110, 18).join("\n");

        assert!(drawn.contains("Mirror push"), "{drawn}");
        assert!(drawn.contains("lazysync-backup"), "{drawn}");
        assert!(!drawn.contains("never deletes"), "{drawn}");
    }

    /// The columns say what they hold.
    ///
    /// Two size-and-date pairs with nothing above them is a puzzle: which
    /// side is which cannot be recovered from the values, and the one you
    /// most need to identify is the one about to be overwritten.
    #[test]
    fn the_columns_are_labelled() {
        let drawn = render(&sample(), 0, 110, 18).join("\n");

        let header = drawn
            .lines()
            .find(|line| line.contains("file"))
            .expect("a header row");

        for label in ["file", "local", "remote", "change"] {
            assert!(header.contains(label), "{label} missing from {header:?}");
        }

        // Named by pane rather than by role: a bisync has rows going both
        // ways, so "source" and "destination" would label different things on
        // different lines.
        assert!(!header.contains("source"), "{header:?}");
        assert!(!header.contains("destination"), "{header:?}");
    }

    /// A section holds its rows, and has to look like it.
    ///
    /// The fold marker used to lead the title *inside* the name column, which
    /// pushed every heading two columns right of the files belonging to it --
    /// so the rows read as standing outside their own section.
    #[test]
    fn a_heading_sits_outside_the_rows_it_holds() {
        let drawn = render(&sample(), 0, 110, 18);

        let heading = drawn
            .iter()
            .find(|line| line.contains("Create"))
            .expect("the Create heading");
        let row = drawn
            .iter()
            .find(|line| line.contains("new.txt"))
            .expect("the row under it");

        // Columns, not bytes: the border and the fold marker are both
        // multi-byte, so `str::find` would report the heading as further
        // right than it is drawn and the comparison would pass for the wrong
        // reason.
        let column = |line: &str, needle: &str| {
            let at = line.find(needle).expect(needle);
            line[..at].chars().count()
        };

        let title = column(heading, "Create");
        let name = column(row, "new.txt");
        let glyph = column(row, "+");
        let marker = column(heading, "\u{25be}");

        assert!(
            marker < title,
            "the fold marker belongs in the gutter, left of the title"
        );
        assert!(
            title < glyph && glyph < name,
            "a row nests under its heading: title at {title}, glyph at {glyph}, name at {name}"
        );
    }

    /// What a backend cannot preserve is said once, where it is true of the
    /// whole plan -- not copied onto every row into a column a quarter its
    /// length.
    #[test]
    fn a_backend_limitation_is_stated_once_above_the_rows() {
        let mut plan = sample();
        plan.caveats
            .push("the remote cannot set timestamps, so the next sync will see these as changed");

        let drawn = render(&plan, 0, 110, 18);
        let said: Vec<&String> = drawn
            .iter()
            .filter(|line| line.contains("cannot set timestamps"))
            .collect();

        assert_eq!(said.len(), 1, "said once, not per row: {said:?}");
        assert!(
            said[0].contains("the next sync will see these as changed"),
            "and said in full, which is the half that was being cut: {:?}",
            said[0]
        );
    }

    /// A caveat that cannot fit beside a size and two dates is marked on the
    /// row and spelled out under the cursor.
    #[test]
    fn a_long_caveat_is_readable_in_full_beneath_the_plan() {
        let long = "the destination is a symlink; writing through it could modify a file outside \
                    the sync root. Not transferred";
        let mut plan = sample();
        plan.rows[2].caveat = Some(long);

        // Cursor on that row: heading, new.txt, heading, changed.txt,
        // danger.txt.
        let drawn = render(&plan, 4, 120, 20).join(" ");

        assert!(
            drawn.contains("outside the sync root"),
            "the end of the sentence has to reach the screen: {drawn:?}"
        );
        assert!(
            drawn.contains('\u{26a0}'),
            "and the row has to say there is something to read"
        );
    }

    /// Nothing is cut without saying so.
    #[test]
    fn a_value_too_wide_for_its_column_is_marked_as_cut() {
        assert_eq!(fit("size differs", CHANGE_WIDTH), "size differs");
        assert_eq!(
            fit("DELETED ONE SIDE, CHANGED THE OTHER", CHANGE_WIDTH),
            "DELETED ONE SIDE, CHANG\u{2026}",
            "the old rendering was `DELETED ONE SIDE, CHANGE`, which is not a \
             shortened warning but a calmer one"
        );
        assert_eq!(fit("abc", 3), "abc");
        assert_eq!(fit("abcd", 3), "ab\u{2026}");
    }

    #[test]
    fn every_row_renders() {
        let palette = crate::config::Theme::default().palette().unwrap();
        let mut plan = sample();

        // Exclude one and add a caveat to another, to cover those branches.
        plan.toggle(0);
        plan.rows[1].caveat = Some("the destination cannot set timestamps");

        for row in &plan.rows {
            let rendered = plan_row(row, &palette, 120);
            let _ = rendered;
        }

        // And at an absurdly narrow width, where the path budget underflows.
        for row in &plan.rows {
            let _ = plan_row(row, &palette, 10);
        }
    }

    #[test]
    fn a_missing_side_renders_as_a_dash_not_a_date() {
        let palette = crate::config::Theme::default().palette().unwrap();

        let line = side(None, &palette, true);
        let text: String = line.spans.iter().map(|s| s.content.as_ref()).collect();
        assert!(text.contains('\u{2014}'), "{text:?}");

        // And a side that exists but has no timestamp.
        let line = side(
            Some(Side {
                size: 10,
                mtime: None,
            }),
            &palette,
            true,
        );
        let text: String = line.spans.iter().map(|s| s.content.as_ref()).collect();
        assert!(text.contains("10 B"), "{text:?}");
        assert!(
            text.contains('\u{2014}') && !text.contains("1970"),
            "a backend with no mtime must not show a fabricated date: {text:?}"
        );
    }

    #[test]
    fn both_sides_are_shown_for_an_overwrite() {
        let palette = crate::config::Theme::default().palette().unwrap();
        let plan = sample();
        let row = plan
            .rows
            .iter()
            .find(|r| r.path == Path::new("changed.txt"))
            .unwrap();

        let source: String = side(row.source, &palette, true)
            .spans
            .iter()
            .map(|s| s.content.as_ref())
            .collect();
        let dest: String = side(row.dest, &palette, true)
            .spans
            .iter()
            .map(|s| s.content.as_ref())
            .collect();

        assert!(source.contains("200 B"), "{source:?}");
        assert!(
            dest.contains("150 B"),
            "the window must show what is being replaced: {dest:?}"
        );
    }
}

#[cfg(test)]
mod protected_rows {
    use super::tests::{entry, render};
    use crate::sync::{
        compare::{Method, Reason},
        plan::{self, Plan},
        safety,
    };

    pub(super) fn guarded_plan() -> Plan {
        let mut plan = Plan {
            rows: vec![
                plan::compare_row(
                    ".htaccess".into(),
                    &entry(200, Some(2000)),
                    &entry(150, Some(1000)),
                    Reason::SizeDiffers,
                    Method::SizeMtime,
                    1,
                ),
                plan::compare_row(
                    "index.php".into(),
                    &entry(200, Some(2000)),
                    &entry(150, Some(1000)),
                    Reason::SizeDiffers,
                    Method::SizeMtime,
                    1,
                ),
            ],
            ..Plan::default()
        };
        plan.sort();

        let safety = crate::config::Safety {
            protect: vec![".htaccess".to_string()],
            ..Default::default()
        };
        safety::check(&mut plan, &safety);
        plan
    }

    /// A protected row is on screen, marked, and distinguishable from one
    /// somebody excluded by hand -- the two mean different things, and only
    /// one of them can be undone with a keystroke.
    #[test]
    fn a_protected_row_is_marked_in_the_gutter() {
        let drawn = render(&guarded_plan(), 0, 110, 16).join("\n");

        let line = drawn
            .lines()
            .find(|line| line.contains(".htaccess"))
            .expect("the row is drawn rather than hidden");
        assert!(
            line.contains("\u{2502}!"),
            "a protected row needs its own marker in the gutter: {line:?}"
        );
    }

    /// Both numbers, in the header, next to the comparison rule -- the other
    /// fact about how this plan was arrived at.
    #[test]
    fn the_header_says_how_many_patterns_and_how_many_matched() {
        let drawn = render(&guarded_plan(), 0, 110, 16).join("\n");
        assert!(drawn.contains("protected: 1 pattern, 1 matched"), "{drawn}");
    }

    /// And says nothing when nothing is configured, rather than a reassuring
    /// zero that would make an unguarded plan look guarded.
    #[test]
    fn an_unguarded_plan_says_nothing_about_protection() {
        let mut plan = guarded_plan();
        plan.protect_patterns = 0;
        plan.protected = 0;

        let drawn = render(&plan, 0, 110, 16).join("\n");
        assert!(!drawn.contains("protected:"), "{drawn}");
    }

    /// An overridden row is the most consequential thing this window can
    /// show: a file the config says never to write, about to be written. It
    /// gets its own marker rather than looking like any other included row,
    /// and the header says how many there are.
    #[test]
    fn an_overridden_row_is_marked_apart_and_counted_in_the_header() {
        let mut plan = guarded_plan();
        let index = plan
            .rows
            .iter()
            .position(|row| row.path == std::path::Path::new(".htaccess"))
            .expect("the protected row");
        plan.rows[index].overridden = true;
        plan.rows[index].included = true;

        let safety = crate::config::Safety {
            protect: vec![".htaccess".to_string()],
            ..Default::default()
        };
        safety::check(&mut plan, &safety);

        let drawn = render(&plan, 0, 110, 16).join("\n");
        let line = drawn
            .lines()
            .find(|line| line.contains(".htaccess"))
            .expect("the row is drawn");
        assert!(
            line.contains("\u{2502}P"),
            "an overridden row must not wear the same mark as a held one: {line:?}"
        );
        assert!(
            drawn.contains("protected: 1 pattern, 1 matched, 1 overridden"),
            "{drawn}"
        );
    }
}
