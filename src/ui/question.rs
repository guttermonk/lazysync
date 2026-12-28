//! The yes/no dialog.
//!
//! Two buttons rather than two letters. The footer used to read `y yes  n no`
//! as a string literal, which is the bug [`super::hint`] exists to prevent:
//! on a Colemak keymap `n` is a motion, so the dialog named a key that did
//! nothing and the only way out was Esc.
//!
//! So the answers are a *selection*. The arrows move between the buttons,
//! Enter takes the selected one, and the letters still answer directly for
//! anybody who knows the question -- each named from the live
//! [`Mode::Question`] keymap, so a rebinding shows up here too.
//!
//! **The selection starts on "no".** Every question lazysync asks guards
//! something it cannot take back, and the keystroke people press without
//! reading is Enter.
//!
//! **The question wraps.** It used to be one line, with the window widened to
//! fit it -- which works until the line is longer than the terminal, and then
//! the end of the question is simply not drawn. A dialog that asks whether to
//! delete something and gets cut off before saying what, or that loses the
//! half of the sentence warning that it cannot be undone, is worse than one
//! that is four lines tall.

use ratatui::{
    layout::Rect,
    style::{Modifier, Style},
    text::{Line, Span},
    widgets::{Block, Clear, Paragraph},
    Frame,
};

use super::{hint, HitMap, Target};
use crate::{
    app::{Answer, App, Question},
    keys::{Action, Mode},
};

/// The width of the button row, which the window never draws narrower than.
const BUTTON_ROW: usize = 2 * BUTTON_WIDTH + GAP;
const BUTTON_WIDTH: usize = 7;
const GAP: usize = 2;

/// The widest the question is allowed to be drawn.
///
/// Not the terminal's width. A dialog stretched across a 200-column screen is
/// one long line your eye has to track back across, and the thing being asked
/// is usually a sentence; this is the width prose is comfortable at. Narrow
/// terminals get less, because [`super::centered`] clamps what it is given.
const MAX_QUESTION: usize = 68;

pub fn draw(frame: &mut Frame<'_>, app: &App, question: &Question, hits: &mut HitMap) {
    let keymap = app.keymaps.get(Mode::Question);

    // `move` rather than `select`: there is nothing to select that is not
    // already in front of you, and what the key does is move between them.
    let keys = hint::line(
        keymap,
        &[
            (Action::PrevChoice, "move"),
            (Action::Submit, "choose"),
            (Action::Apply, "yes"),
            (Action::Cancel, "no"),
        ],
    );

    // Wrapped before anything is measured, because the number of lines
    // decides both how tall the window is and which row the buttons are on --
    // and the hit map has to agree with the drawing about that.
    // `clamp` rather than `min` then `max`, which clippy reads as the same
    // thing: the bounds are a constant and a literal, so it cannot panic.
    let room = (frame.area().width as usize)
        .saturating_sub(6)
        .clamp(1, MAX_QUESTION);
    let asked = wrap(&question.text, room);

    // Wide enough for whichever line is longest, so the keys are never the
    // thing that gets cut off.
    let content = asked
        .iter()
        .map(|line| line.chars().count())
        .max()
        .unwrap_or(0)
        .max(keys.chars().count())
        .max(BUTTON_ROW);
    let width = content as u16 + 6;
    // A blank, the question, a blank, the buttons, the keys, and two borders.
    let height = asked.len() as u16 + 6;
    let area = super::centered(frame.area(), width, height);

    // Counted from inside the border: a blank, the question's lines, a blank,
    // and then them.
    let button_line = asked.len() as u16 + 2;

    // Centred under the question rather than tucked against the left border,
    // because the two buttons are what the window is asking you to look at.
    let inner = area.width.saturating_sub(2) as usize;
    let pad = inner.saturating_sub(BUTTON_ROW) / 2;
    let buttons = Line::from(vec![
        Span::raw(" ".repeat(pad)),
        button(app, "yes", question.answer == Answer::Yes),
        Span::raw(" ".repeat(GAP)),
        button(app, "no", question.answer == Answer::No),
    ]);

    // The two buttons, in the same arithmetic that drew them. They are the
    // one place in lazysync that looks like something to click, so they had
    // better be.
    let left = area.x + 1 + pad as u16;
    for (offset, answer) in [
        (0, Answer::Yes),
        (BUTTON_WIDTH as u16 + GAP as u16, Answer::No),
    ] {
        hits.push(
            Rect {
                x: left + offset,
                y: area.y + 1 + button_line,
                width: BUTTON_WIDTH as u16,
                height: 1,
            },
            Target::Answer(answer),
        );
    }

    let mut lines = vec![Line::from("")];
    lines.extend(asked.into_iter().map(|line| {
        Line::from(Span::styled(
            format!("  {line}"),
            Style::default().fg(app.palette.fg),
        ))
    }));
    lines.push(Line::from(""));
    lines.push(buttons);
    lines.push(Line::from(Span::styled(
        keys,
        Style::default().fg(app.palette.dim),
    )));

    frame.render_widget(Clear, area);
    frame.render_widget(
        Paragraph::new(lines).block(
            Block::bordered()
                .border_style(Style::default().fg(app.palette.warn))
                .title_top(Line::from(Span::styled(
                    " confirm ",
                    Style::default()
                        .fg(app.palette.warn)
                        .add_modifier(Modifier::BOLD),
                ))),
        ),
        area,
    );
}

/// Break `text` into lines of at most `width` characters, on spaces.
///
/// Done here rather than with ratatui's `Wrap`, which would wrap the
/// paragraph for free and leave this function not knowing how many lines it
/// produced. That number decides the window's height *and* the row the
/// buttons are drawn on -- and the hit map is built from the same arithmetic,
/// so a disagreement between the two would be a button you can see and cannot
/// click.
///
/// A word longer than the width is broken rather than allowed to overflow:
/// archive ids and paths are both long and unbreakable, and a line that runs
/// past the border is the bug this is fixing.
fn wrap(text: &str, width: usize) -> Vec<String> {
    let mut lines: Vec<String> = Vec::new();
    let mut line = String::new();

    for word in text.split_whitespace() {
        let mut word = word;

        // A word that cannot fit on a line of its own, chopped at the width
        // until what is left can.
        while word.chars().count() > width {
            if !line.is_empty() {
                lines.push(std::mem::take(&mut line));
            }
            let head: String = word.chars().take(width).collect();
            let consumed = head.len();
            lines.push(head);
            word = &word[consumed..];
        }

        let room_for = if line.is_empty() {
            word.chars().count()
        } else {
            line.chars().count() + 1 + word.chars().count()
        };
        if room_for > width && !line.is_empty() {
            lines.push(std::mem::take(&mut line));
        }
        if !line.is_empty() {
            line.push(' ');
        }
        line.push_str(word);
    }

    if !line.is_empty() {
        lines.push(line);
    }
    // An empty question is still a window with a shape.
    if lines.is_empty() {
        lines.push(String::new());
    }
    lines
}

/// One button, bracketed so the selection survives a terminal that drops
/// colour -- which is also how it reads over ssh in a 16-colour TERM.
///
/// Every spelling is [`BUTTON_WIDTH`] wide, selected or not, so moving
/// between the two does not make the row jump.
fn button<'a>(app: &App, label: &str, selected: bool) -> Span<'a> {
    if selected {
        Span::styled(
            format!("[ {label:^3} ]"),
            Style::default()
                .fg(app.palette.warn)
                .add_modifier(Modifier::BOLD | Modifier::REVERSED),
        )
    } else {
        Span::styled(
            format!("  {label:^3}  "),
            Style::default().fg(app.palette.dim),
        )
    }
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;

    use ratatui::{backend::TestBackend, Terminal};

    use crate::{
        app::{Answer, App, Overlay, Pending, Question},
        config::Config,
        keys::{Action, KeyCombo, Keymap, KeymapSection, Mode, Scope},
    };

    /// Render the whole frame, so what is asserted is what a user sees.
    fn screen(app: &mut App) -> String {
        let mut terminal = Terminal::new(TestBackend::new(90, 12)).unwrap();
        terminal.draw(|frame| crate::ui::draw(frame, app)).unwrap();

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

    fn app_with(config: Config) -> App {
        let dir = tempfile::tempdir().unwrap();
        let here = dir.path().to_path_buf();
        let mut app = App::new(config, here.clone(), here).unwrap();
        app.overlay = Overlay::Question(Question::new(
            "Close the connection?",
            Pending::LeaveConnection,
            Pending::Nothing,
        ));
        app
    }

    #[test]
    fn the_dialog_opens_on_no() {
        let mut app = app_with(Config::default());
        let drawn = screen(&mut app);

        assert!(drawn.contains("[ no"), "{drawn}");
        assert!(!drawn.contains("[ yes"), "{drawn}");
    }

    /// Enter is the keystroke people press without reading, so it must take
    /// the selection -- which is "no" until they move.
    #[test]
    fn enter_declines_until_the_selection_moves() {
        let mut app = app_with(Config::default());

        app.handle(Action::Submit);
        assert!(
            matches!(app.overlay, Overlay::None),
            "the dialog should have closed"
        );
        assert!(
            app.panes[1].vfs.scheme() == "local",
            "nothing was connected, so nothing should have changed"
        );

        let mut app = app_with(Config::default());
        app.handle(Action::NextChoice);
        let drawn = screen(&mut app);
        assert!(drawn.contains("[ yes"), "{drawn}");
    }

    /// The bug this module was rewritten for: a keymap that moves `n` onto a
    /// motion must not leave the dialog advertising `n no`.
    #[test]
    fn the_footer_names_the_keys_the_user_actually_has() {
        let config: Config = toml::from_str(
            r#"
[keys.question]
set = [
    ["Cancel", "esc"],
    ["Apply", "u"],
]
"#,
        )
        .unwrap();

        let mut app = app_with(config);
        let drawn = screen(&mut app);

        assert!(drawn.contains("u yes"), "the rebound yes key: {drawn}");
        assert!(
            !drawn.contains("n no"),
            "`n` is not bound to anything here any more: {drawn}"
        );
        assert!(drawn.contains("esc no"), "{drawn}");
    }

    /// An action nobody bound is not offered, rather than offered with no
    /// key. The *button* stays -- it is what the selection points at -- but
    /// the footer names only keys that work.
    #[test]
    fn an_unbound_answer_is_left_out_of_the_footer() {
        let sections = BTreeMap::from([(
            Scope::One(Mode::Question),
            KeymapSection {
                base: Some(Keymap(vec![(
                    Action::Cancel,
                    KeyCombo::chord("esc".split('+').map(|k| k.parse().unwrap())),
                )])),
                ..Default::default()
            },
        )]);

        let mut app = app_with(Config {
            keys: sections,
            ..Default::default()
        });
        let drawn = screen(&mut app);

        let footer = drawn
            .lines()
            .find(|line| line.contains("esc no"))
            .unwrap_or_else(|| panic!("no footer in {drawn}"));
        assert!(
            !footer.contains("yes"),
            "nothing is bound to yes, so the footer must not offer it: {footer:?}"
        );
    }

    /// Both buttons are drawn whichever one is selected, so the dialog never
    /// looks like it has one answer.
    #[test]
    fn both_answers_are_always_on_screen() {
        let mut app = app_with(Config::default());
        for _ in 0..2 {
            let drawn = screen(&mut app);
            assert!(drawn.contains("yes"), "{drawn}");
            assert!(drawn.contains("no"), "{drawn}");
            app.handle(Action::NextChoice);
        }
    }

    /// The reported bug: a long question was drawn as one line and ran off
    /// the side of the screen, taking the half of the sentence that said the
    /// deletion could not be undone with it.
    #[test]
    fn a_long_question_is_wrapped_rather_than_cut_off() {
        let mut app = app_with(Config::default());
        app.overlay = Overlay::Question(Question::new(
            "Delete the archive 20261228-012908-sandbox (\"Mobile responsive design 1st \
             release\", 2597 files, 206 M)? The copy and the note go together, and neither \
             can be undone.",
            Pending::Nothing,
            Pending::Nothing,
        ));

        let drawn = screen(&mut app);

        for fragment in [
            "Delete the archive",
            "2597 files",
            "neither",
            "can be undone.",
        ] {
            assert!(
                drawn.contains(fragment),
                "{fragment:?} did not survive the drawing:\n{drawn}"
            );
        }

        // And the window is still a window: nothing drawn outside its border.
        for line in drawn.lines().filter(|line| line.contains('\u{2502}')) {
            assert!(
                line.trim_end().ends_with('\u{2502}'),
                "a line ran past the right border:\n{line}"
            );
        }
    }

    /// The buttons move down as the question grows, and the hit map has to
    /// move with them -- otherwise they are visible and unclickable.
    #[test]
    fn the_buttons_stay_clickable_under_a_wrapped_question() {
        let mut app = app_with(Config::default());
        app.overlay = Overlay::Question(Question::new(
            "Delete the archive 20261228-012908-sandbox (\"Mobile responsive design 1st \
             release\", 2597 files, 206 M)? The copy and the note go together, and neither \
             can be undone.",
            Pending::Nothing,
            Pending::Nothing,
        ));

        let drawn = screen(&mut app);
        let (row, column) = drawn
            .lines()
            .enumerate()
            .find_map(|(row, line)| line.find("[ no").map(|column| (row as u16, column as u16)))
            .expect("the selected button is drawn");

        assert!(
            matches!(
                app.hits.at(column + 2, row),
                Some(crate::ui::Target::Answer(Answer::No))
            ),
            "the hit map must agree with what was drawn at row {row}"
        );
    }

    #[test]
    fn selecting_yes_and_submitting_acts() {
        let mut app = app_with(Config::default());
        app.handle(Action::PrevChoice);

        if let Overlay::Question(question) = &app.overlay {
            assert_eq!(question.answer, Answer::Yes, "one move flips the selection");
        } else {
            panic!("the dialog closed on a move");
        }

        app.handle(Action::Submit);
        assert!(matches!(app.overlay, Overlay::None));
    }
}

#[cfg(test)]
mod wrapping {
    use super::wrap;

    #[test]
    fn a_short_question_is_one_line() {
        assert_eq!(wrap("Close the connection?", 40), ["Close the connection?"]);
    }

    /// The reported case: a delete confirmation that named an archive, its
    /// note, its size and the fact that it cannot be undone, drawn as one
    /// line and cut off at the border.
    #[test]
    fn a_long_question_breaks_on_spaces() {
        let text = "Delete the archive 20261228-012908-sandbox (\"Mobile responsive design 1st \
                    release\", 2597 files, 206 M)? The copy and the note go together, and \
                    neither can be undone.";
        let lines = wrap(text, 60);

        assert!(lines.len() > 1, "it has to wrap at all: {lines:?}");
        for line in &lines {
            assert!(
                line.chars().count() <= 60,
                "{line:?} is wider than the window"
            );
            assert!(!line.starts_with(' '), "no line begins mid-gap: {line:?}");
        }
        assert_eq!(
            lines.join(" "),
            text.split_whitespace().collect::<Vec<_>>().join(" "),
            "every word survives, in order"
        );
    }

    /// An archive id is one word and longer than a narrow window, and a line
    /// that overflows the border is the thing being fixed.
    #[test]
    fn a_word_too_long_for_the_line_is_broken_rather_than_overflowing() {
        let lines = wrap("Delete 20261228-012908-sandbox-subdomain?", 12);
        for line in &lines {
            assert!(line.chars().count() <= 12, "{line:?}");
        }
        assert_eq!(
            lines.concat().replace(' ', ""),
            "Delete20261228-012908-sandbox-subdomain?",
            "and nothing is lost in the breaking: {lines:?}"
        );
    }

    #[test]
    fn an_empty_question_still_has_a_line() {
        assert_eq!(wrap("", 20), [""]);
    }
}
