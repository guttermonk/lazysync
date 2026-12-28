//! One line of editable text, and where the caret is in it.
//!
//! Shared by the connection form's text fields and by the prompts -- rename,
//! new file, new directory, chmod, search and the password box -- which were
//! each a bare `String` that could only be appended to and backspaced from.
//! Fixing one character in the middle of a name meant deleting everything
//! after it and typing it again.
//!
//! The caret is a *byte* offset, because that is what `String::insert` and
//! `String::remove` take, and it is only ever moved to a character boundary:
//! a caret halfway through a multi-byte character would panic both of them.
//! Paths and passwords are not ASCII-only, so that is an ordinary case rather
//! than a theoretical one.

/// Text being edited, with a caret.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct TextInput {
    value: String,
    caret: usize,
}

impl TextInput {
    /// Existing text, with the caret at the end of it.
    ///
    /// The end rather than the start because the callers open on a value that
    /// is already nearly right -- a bookmark being edited, a filename being
    /// renamed -- and appending is the common thing to do to one.
    pub fn new(value: impl Into<String>) -> Self {
        let value = value.into();
        Self {
            caret: value.len(),
            value,
        }
    }

    pub fn as_str(&self) -> &str {
        &self.value
    }

    /// Take the text, dropping the caret with it.
    ///
    /// For the moment a prompt is accepted and its input stops being
    /// something that is being edited.
    pub fn into_string(self) -> String {
        self.value
    }

    pub fn is_empty(&self) -> bool {
        self.value.is_empty()
    }

    /// How many characters there are, which for a secret is all a renderer is
    /// allowed to know: the password window draws one `*` per character and
    /// must never be handed the characters themselves.
    pub fn char_count(&self) -> usize {
        self.value.chars().count()
    }

    /// The part of the value that fits in `room`, and where the caret is in
    /// it.
    ///
    /// A field narrower than its contents has to show *the part being typed
    /// in*, which is wherever the caret is. Without this a long value is
    /// clipped at the right edge and everything after it is invisible --
    /// typed, stored, and impossible to read back or correct. Reported
    /// against the archive note, whose prompt label left about forty columns
    /// for a sentence.
    ///
    /// The window is anchored to the caret rather than to the end, so moving
    /// left into a long value scrolls it back into view instead of leaving
    /// the cursor somewhere off screen.
    pub fn window(&self, room: usize) -> (String, usize) {
        let room = room.max(1);
        let caret = self.caret_col();
        // One past the last character, so the block cursor at the end of the
        // value has a column of its own to sit in.
        let total = self.char_count() + 1;

        let end = if total <= room {
            total
        } else {
            (caret + 1).max(room).min(total)
        };
        let start = end.saturating_sub(room);

        (
            self.value
                .chars()
                .skip(start)
                .take(end.saturating_sub(start))
                .collect(),
            caret - start,
        )
    }

    /// How many characters sit before the caret.
    ///
    /// Columns, for drawing: a renderer splits the string here, and a byte
    /// offset would put the caret in the wrong place the moment the text
    /// contains anything non-ASCII.
    pub fn caret_col(&self) -> usize {
        self.value[..self.caret].chars().count()
    }

    pub fn insert(&mut self, ch: char) {
        self.value.insert(self.caret, ch);
        self.caret += ch.len_utf8();
    }

    /// Delete the character before the caret.
    pub fn backspace(&mut self) {
        if let Some(previous) = self.previous_boundary() {
            self.value.remove(previous);
            self.caret = previous;
        }
    }

    /// Delete the character under the caret, leaving it where it is.
    pub fn delete(&mut self) {
        if self.caret < self.value.len() {
            self.value.remove(self.caret);
        }
    }

    pub fn left(&mut self) {
        if let Some(previous) = self.previous_boundary() {
            self.caret = previous;
        }
    }

    pub fn right(&mut self) {
        if let Some(next) = self.next_boundary() {
            self.caret = next;
        }
    }

    pub const fn start(&mut self) {
        self.caret = 0;
    }

    pub const fn end(&mut self) {
        self.caret = self.value.len();
    }

    fn previous_boundary(&self) -> Option<usize> {
        self.value[..self.caret]
            .chars()
            .next_back()
            .map(|ch| self.caret - ch.len_utf8())
    }

    fn next_boundary(&self) -> Option<usize> {
        self.value[self.caret..]
            .chars()
            .next()
            .map(|ch| self.caret + ch.len_utf8())
    }
}

impl From<&str> for TextInput {
    fn from(value: &str) -> Self {
        Self::new(value)
    }
}

impl From<String> for TextInput {
    fn from(value: String) -> Self {
        Self::new(value)
    }
}

#[cfg(test)]
mod tests {
    /// A value that fits is shown whole, caret where it is.
    #[test]
    fn a_short_value_is_its_own_window() {
        let input = TextInput::new("pre-responsive");
        let (shown, caret) = input.window(40);
        assert_eq!(shown, "pre-responsive");
        assert_eq!(caret, 14, "the caret sits one past the end");
    }

    /// Typing past the right edge scrolls, rather than hiding what is being
    /// typed. The tail is what you are looking at while you type.
    #[test]
    fn a_long_value_shows_the_end_while_typing() {
        let input = TextInput::new("a note that is far longer than the field it is in");
        let (shown, caret) = input.window(10);

        // Nine characters and a column for the block cursor past them, which
        // is why the window is one wider than the text it shows.
        assert_eq!(shown.chars().count(), 9);
        assert!(
            "a note that is far longer than the field it is in".ends_with(&shown),
            "the window must be the tail while the caret is at the end: {shown:?}"
        );
        assert_eq!(caret, 9, "with the caret just past it: {caret}");
    }

    /// Moving back into a long value brings that part into view, which is the
    /// whole reason the window follows the caret instead of the end.
    #[test]
    fn the_window_follows_the_caret_backwards() {
        let mut input = TextInput::new("0123456789abcdef");
        input.start();
        let (shown, caret) = input.window(6);

        assert_eq!(shown, "012345");
        assert_eq!(caret, 0);
    }

    /// A field with no room at all must not panic, which is what a
    /// `saturating_sub` away from a slice index is for.
    #[test]
    fn a_window_of_nothing_still_answers() {
        let (shown, caret) = TextInput::new("something").window(0);
        assert!(shown.chars().count() <= 1, "{shown:?}");
        assert_eq!(caret, 0);
    }

    use super::*;

    /// The complaint this exists for: fixing a typo in the middle of a value
    /// used to mean deleting everything after it and typing it again.
    #[test]
    fn a_character_can_be_inserted_in_the_middle() {
        let mut text = TextInput::new("exmple.com");

        for _ in 0..8 {
            text.left();
        }
        text.insert('a');

        assert_eq!(text.as_str(), "example.com");
        assert_eq!(
            text.caret_col(),
            3,
            "the caret follows what was typed, so the next character lands after it"
        );
    }

    #[test]
    fn backspace_takes_the_character_behind_the_caret_and_delete_the_one_under_it() {
        let mut text = TextInput::new("hosts");
        text.backspace();
        assert_eq!(text.as_str(), "host");

        text.start();
        text.delete();
        assert_eq!(text.as_str(), "ost");
        assert_eq!(text.caret_col(), 0, "delete leaves the caret where it was");
    }

    /// Both ends are walls, not wraps: a caret that jumped to the far end of
    /// the value on one keypress too many would move text you were not
    /// looking at.
    #[test]
    fn the_caret_stops_at_both_ends() {
        let mut text = TextInput::new("ab");

        text.start();
        text.left();
        assert_eq!(text.caret_col(), 0);

        text.end();
        text.right();
        assert_eq!(text.caret_col(), 2);

        // And deleting at either end does nothing rather than panicking.
        text.delete();
        text.start();
        text.backspace();
        assert_eq!(text.as_str(), "ab");
    }

    /// A byte offset moved by one would land inside a multi-byte character
    /// and panic `String::insert`. Paths and passwords are not ASCII-only.
    #[test]
    fn the_caret_steps_over_whole_characters() {
        let mut text = TextInput::new("naïve");

        text.left();
        text.left();
        text.left();
        text.insert('-');

        assert_eq!(text.as_str(), "na-ïve");

        text.start();
        for _ in 0..4 {
            text.right();
        }
        text.backspace();
        assert_eq!(text.as_str(), "na-ve");
    }

    #[test]
    fn taking_the_text_gives_back_what_was_typed() {
        let mut text = TextInput::new("");
        for ch in "box".chars() {
            text.insert(ch);
        }
        assert_eq!(text.into_string(), "box");
    }
}
