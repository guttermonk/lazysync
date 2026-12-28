//! The archive list.
//!
//! Shaped like [`super::log`] rather than invented: a list you scroll with a
//! detail panel under it and a footer drawn from the resolved keymap. The two
//! screens answer neighbouring questions -- "what happened" and "what is
//! kept" -- and a reader who has used one should not have to learn the other.
//!
//! Newest first, for the log's reason: a history read from the top is one
//! whose useful end is a thousand rows down.
//!
//! The note is the row. Everything else about an archive -- its root, its
//! size, how much of it is shared with the archive before it -- is in the
//! detail panel, because the question this screen is opened with is "which
//! copy was the one from before the rewrite", and the answer to that is prose
//! somebody typed.
//!
//! **Notes are written here too**, in a box of their own where the detail
//! panel sits. They began on the status line, as every other prompt does, and
//! that was wrong twice over: the label -- `note for the archive of <root>` --
//! took most of a line before a character was typed, and a status line does
//! not scroll, so the rest of a sentence was typed into somewhere it could
//! not be read back from. A note is also the one prompt whose answer wants
//! company: what you called the *last* one is the best guide to what to call
//! this one, and it is on screen above the box.

use ratatui::{
    layout::{Constraint, Layout, Rect},
    style::{Modifier, Style},
    text::{Line, Span},
    widgets::{Block, List, ListItem, ListState, Paragraph, Wrap},
    Frame,
};

use super::{hint, HitMap, Target};
use crate::{
    app::{App, Prompt},
    archive::Meta,
    config::Palette,
    keys::{Action, Keymap, Mode},
};

/// `writing` is the note being typed, when one is.
pub fn draw(
    frame: &mut Frame<'_>,
    app: &App,
    archives: &[Meta],
    cursor: usize,
    writing: Option<&Prompt>,
    area: Rect,
    hits: &mut HitMap,
) {
    // Where a *new* archive would go, which is what the header names. The
    // list below it may well be wider than that one directory: a bookmark can
    // keep its archives somewhere of its own, and this screen reads every
    // store any bookmark names so that none of them can hide.
    let writing_to = app.archive_dir();
    let palette = &app.palette;

    // While a note is being written the box carries its own two keys, so the
    // screen's footer is not drawn and the row it would have taken goes to
    // the box instead of being left blank.
    let (lower, footer_height) = if writing.is_some() { (6, 0) } else { (7, 1) };
    let [header, body, detail, footer] = Layout::vertical([
        Constraint::Length(1),
        Constraint::Min(5),
        Constraint::Length(lower),
        Constraint::Length(footer_height),
    ])
    .areas(area);

    frame.render_widget(
        Paragraph::new(Line::from(vec![
            Span::styled(
                " Archives  ",
                Style::default()
                    .fg(palette.accent)
                    .add_modifier(Modifier::BOLD),
            ),
            Span::styled(
                writing_to.display().to_string(),
                Style::default().fg(palette.dim),
            ),
        ])),
        header,
    );

    if archives.is_empty() {
        frame.render_widget(
            Paragraph::new(vec![
                Line::from(""),
                Line::from(Span::styled(
                    format!(
                        "  Nothing archived yet.{} takes a copy of the focused pane's tree and \
                         asks what to call it.",
                        hint::key_for(app.keymaps.get(Mode::Browser), Action::TakeArchive)
                            .map(|key| format!(" {key} in the browser"))
                            .unwrap_or_default()
                    ),
                    Style::default().fg(palette.dim),
                )),
            ])
            .wrap(Wrap { trim: false }),
            body,
        );
        // Before the first archive exists there is no list, and the box is
        // the entire point of the screen being up.
        match writing {
            Some(prompt) => draw_note(frame, app, prompt, palette, detail),
            None => draw_footer(frame, palette, app.keymaps.get(Mode::Archives), footer),
        }
        return;
    }

    let items: Vec<ListItem<'_>> = archives
        .iter()
        .map(|meta| {
            // An unfinished archive is the remains of a run, not a short one,
            // and it is the only thing on this screen that cannot be
            // restored -- so it is the only thing coloured as a problem.
            let color = if meta.complete {
                palette.fg
            } else {
                palette.danger
            };
            ListItem::new(Line::from(Span::styled(
                format!(" {}", meta.summary()),
                Style::default().fg(color),
            )))
        })
        .collect();

    let block = Block::bordered().border_style(Style::default().fg(palette.border_focused));
    // Taken before the block is handed to the list, which consumes it.
    let inner = block.inner(body);
    let list = List::new(items)
        .block(block)
        .highlight_style(palette.cursor_style());

    let mut state = ListState::default().with_selected(Some(cursor.min(archives.len() - 1)));
    frame.render_stateful_widget(list, body, &mut state);

    hits.rows(inner, state.offset(), archives.len(), Target::ArchiveEntry);

    match writing {
        Some(prompt) => draw_note(frame, app, prompt, palette, detail),
        None => {
            draw_detail(frame, archives.get(cursor), &writing_to, palette, detail);
            draw_footer(frame, palette, app.keymaps.get(Mode::Archives), footer);
        }
    }
}

/// The note being typed, in a box of its own.
///
/// Full width, so the room for a note is the width of the terminal rather
/// than whatever a label left over, and windowed on the caret so a sentence
/// longer than the box can still be read back and corrected --
/// [`crate::ui::text_input::TextInput::window`].
fn draw_note(frame: &mut Frame<'_>, app: &App, prompt: &Prompt, palette: &Palette, area: Rect) {
    let keys = hint::line(
        app.keymaps.get(Mode::Prompt),
        &[(Action::Submit, "save"), (Action::Cancel, "cancel")],
    );

    let block = Block::bordered()
        // `accent`, like the password window: this is a request for input,
        // not a warning about something destructive.
        .border_style(Style::default().fg(palette.accent))
        .title_top(Line::from(Span::styled(
            format!(" {} ", prompt.kind.title()),
            Style::default()
                .fg(palette.accent)
                .add_modifier(Modifier::BOLD),
        )));
    let inner = block.inner(area);
    frame.render_widget(block, area);

    // Two columns of padding, and one for the block cursor at the end.
    let room = (inner.width as usize).saturating_sub(2);
    let (shown, caret) = prompt.input.window(room);

    let mut lines = Vec::new();
    if let Some(subject) = prompt.kind.subject() {
        lines.push(Line::from(Span::styled(
            format!(" {subject}"),
            Style::default().fg(palette.dim),
        )));
    }

    let style = Style::default().fg(palette.fg);
    let mut spans = vec![
        Span::styled(" ", style),
        Span::styled(shown.chars().take(caret).collect::<String>(), style),
    ];
    match shown.chars().nth(caret) {
        Some(under) => {
            spans.push(Span::styled(
                under.to_string(),
                style.add_modifier(Modifier::REVERSED),
            ));
            spans.push(Span::styled(
                shown.chars().skip(caret + 1).collect::<String>(),
                style,
            ));
        }
        None => spans.push(Span::styled(
            "\u{2588}",
            Style::default().fg(palette.accent),
        )),
    }
    lines.push(Line::from(spans));
    lines.push(Line::from(Span::styled(
        format!(" {}", keys.trim_start()),
        Style::default().fg(palette.dim),
    )));

    frame.render_widget(Paragraph::new(lines), inner);
}

/// What the selected archive is a copy of, and what it cost.
fn draw_detail(
    frame: &mut Frame<'_>,
    meta: Option<&Meta>,
    writing_to: &std::path::Path,
    palette: &Palette,
    area: Rect,
) {
    let Some(meta) = meta else {
        return;
    };

    let mut lines = vec![
        Line::from(Span::styled(
            format!(" {}", meta.root.display()),
            Style::default().fg(palette.dim),
        )),
        Line::from(Span::styled(
            format!(
                "  {} files in {} directories \u{b7} {} on disk \u{b7} {} if nothing were shared",
                meta.files,
                meta.dirs,
                crate::ui::format_size(meta.unshared_bytes()),
                crate::ui::format_size(meta.bytes)
            ),
            Style::default().fg(palette.fg),
        )),
    ];

    // Said only when it is not where new archives are going, since otherwise
    // it repeats the header -- and a line that is always there is a line
    // nobody reads when it matters.
    if meta.store != writing_to {
        lines.push(Line::from(Span::styled(
            format!("  kept in {}", meta.store.display()),
            Style::default().fg(palette.dim),
        )));
    }

    if meta.linked > 0 {
        lines.push(Line::from(Span::styled(
            format!("  {} files shared with an earlier archive", meta.linked),
            Style::default().fg(palette.ok),
        )));
    }

    // The reason the store is not thirteen full trees, when it is not
    // working. Said here as well as on the status line at the time, because
    // the status line is gone by the next keystroke and this is where
    // somebody comes to ask why the disk is full.
    if let Some(why) = &meta.dedup_unavailable {
        lines.push(Line::from(Span::styled(
            format!("  nothing was shared: {why}"),
            Style::default()
                .fg(palette.warn)
                .add_modifier(Modifier::BOLD),
        )));
    }

    if meta.symlinks_skipped > 0 {
        lines.push(Line::from(Span::styled(
            format!(
                "  {} symlinks were not copied, as a sync does not copy them either",
                meta.symlinks_skipped
            ),
            Style::default().fg(palette.warn),
        )));
    }

    if !meta.complete {
        lines.push(Line::from(Span::styled(
            "  This copy never finished, so there is no whole tree in it to put back. Delete it.",
            Style::default()
                .fg(palette.danger)
                .add_modifier(Modifier::BOLD),
        )));
    }

    frame.render_widget(Paragraph::new(lines).wrap(Wrap { trim: false }), area);
}

fn draw_footer(frame: &mut Frame<'_>, palette: &Palette, keymap: &Keymap, area: Rect) {
    // `MoveDown`/`MoveUp` read as one idea, as they do in the log's footer.
    let movement = [
        hint::key_for(keymap, Action::MoveDown),
        hint::key_for(keymap, Action::MoveUp),
    ]
    .into_iter()
    .flatten()
    .collect::<Vec<_>>()
    .join("/");

    let mut parts = Vec::new();
    if !movement.is_empty() {
        parts.push(format!("{movement} move"));
    }
    let rest = hint::line(
        keymap,
        &[
            (Action::RestoreArchive, "restore"),
            // Named in full, because the difference between the two restores
            // is the only thing on this screen that deletes anything.
            (Action::RestoreArchiveExactly, "restore exactly (deletes)"),
            (Action::EditNote, "note"),
            (Action::DeleteArchive, "delete"),
            (Action::Cancel, "back"),
            (Action::Help, "help"),
        ],
    );
    if !rest.is_empty() {
        parts.push(rest.trim_start().to_string());
    }

    frame.render_widget(
        Paragraph::new(Line::from(Span::styled(
            format!(" {}", parts.join(" \u{b7} ")),
            Style::default().fg(palette.dim),
        ))),
        area,
    );
}

#[cfg(test)]
mod tests {
    use std::path::PathBuf;

    use chrono::Utc;

    use super::*;

    fn meta() -> Meta {
        Meta {
            id: "20261227-140311-sandbox".into(),
            note: "pre-responsive design".into(),
            root: PathBuf::from("/home/greg/site/sandbox"),
            created: Utc::now(),
            files: 1_204,
            dirs: 96,
            bytes: 2_800_000_000,
            linked: 1_190,
            linked_bytes: 2_700_000_000,
            dedup_unavailable: None,
            symlinks_skipped: 0,
            complete: true,
            store: PathBuf::from("/home/greg/.local/share/lazysync/archives"),
        }
    }

    /// The note is what the row is for: the question brought to this screen
    /// is which copy was which, and only the note answers it.
    #[test]
    fn a_row_leads_with_its_note() {
        let summary = meta().summary();
        assert!(summary.contains("pre-responsive design"), "{summary}");
    }

    /// What the store costs is the number people come looking for, and it is
    /// not the number a `du` of one archive would give.
    #[test]
    fn the_detail_separates_what_is_kept_from_what_is_shared() {
        let meta = meta();
        assert_eq!(meta.unshared_bytes(), 100_000_000);
        assert!(
            meta.unshared_bytes() < meta.bytes,
            "a shared archive costs less than the tree it holds"
        );
    }

    /// The one row on this screen that cannot be restored has to look
    /// different from the ones that can.
    #[test]
    fn an_unfinished_archive_is_marked_rather_than_listed_as_normal() {
        let mut meta = meta();
        meta.complete = false;
        assert!(meta.summary().contains("INCOMPLETE"));
    }
}
