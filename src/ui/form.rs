//! The connection form.
//!
//! This is the *only* screen that shows a connection's details. The bookmark
//! list shows a name; opening a bookmark shows a name and, if it needs one, a
//! password prompt. Host, port, username, key path and remote path appear
//! here and nowhere else.
//!
//! The form is a flat list of typed fields rather than a widget tree, because
//! what it has to do is narrow -- edit one value at a time, validate on save
//! -- and a list keeps the keymap honest: there is one cursor, and `Tab` moves
//! it.

use std::path::PathBuf;

use super::text_input::TextInput;
use crate::{
    bookmarks::Bookmark,
    config::SyncMode,
    connection::{AuthMethod, Protocol, Target},
};

/// The `Enter syncs` choice that means "do not".
///
/// A word rather than an empty option, because a blank row in a column of
/// filled ones reads as a field somebody forgot rather than as a setting.
const NO_DEFAULT_SYNC: &str = "off";

/// Which field of the form a row edits.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FieldId {
    Name,
    Protocol,
    Host,
    Port,
    Username,
    Auth,
    IdentityFile,
    RemotePath,
    LocalPath,
    SyncProfile,
    ArchiveDir,
    Protect,
    DefaultSync,
    SyncBrowse,
    RememberPassword,
}

/// What a field holds, which decides how keys reach it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Value {
    /// Free text. Printable keys insert at the caret; backspace deletes
    /// behind it; the arrow keys move it.
    Text(TextInput),
    /// One of a fixed set, cycled with the arrow keys.
    Choice {
        options: Vec<String>,
        selected: usize,
    },
    /// A flag, toggled with the arrow keys.
    Flag(bool),
}

impl Value {
    /// What the row shows, whatever kind of value it holds.
    pub fn as_text(&self) -> &str {
        match self {
            Self::Text(text) => text.as_str(),
            Self::Choice { options, selected } => options.get(*selected).map_or("", String::as_str),
            Self::Flag(true) => "yes",
            Self::Flag(false) => "no",
        }
    }

    /// Whether typed characters go into this field.
    const fn takes_text(&self) -> bool {
        matches!(self, Self::Text(_))
    }

    fn cycle(&mut self, forward: bool) {
        match self {
            Self::Text(_) => {}
            Self::Choice { options, selected } => {
                if options.is_empty() {
                    return;
                }
                let len = options.len();
                *selected = if forward {
                    (*selected + 1) % len
                } else {
                    (*selected + len - 1) % len
                };
            }
            Self::Flag(flag) => *flag = !*flag,
        }
    }
}

/// One row of the form.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Field {
    pub id: FieldId,
    pub label: &'static str,
    pub value: Value,
    /// Shown dimmed when the field is empty, to say what would be used.
    pub placeholder: &'static str,
    /// One line of explanation under the cursor.
    pub hint: &'static str,
}

/// The form, as edited.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ConnectionForm {
    pub fields: Vec<Field>,
    pub cursor: usize,
    /// Name of the bookmark being edited, or `None` when adding.
    ///
    /// Kept so that renaming an existing bookmark replaces it rather than
    /// leaving the old name behind as a duplicate.
    pub editing: Option<String>,
    /// Validation message from the last failed save.
    pub error: Option<String>,
    /// `protect` exactly as the bookmark held it when the form opened.
    ///
    /// The row shows the patterns separated by spaces, which is the one
    /// shape a single-line field can hold -- so a pattern containing a space
    /// could not survive being split back apart. Kept here so that an
    /// untouched row saves the list verbatim instead, and only an edit is
    /// read back through the separator. Editing a connection can then not
    /// quietly rewrite a list it merely displayed.
    protect_source: Vec<String>,
}

impl ConnectionForm {
    /// A blank form for a new connection.
    ///
    /// `allow_insecure` is `connection.allow_insecure`: with it off, a
    /// protocol that sends credentials in the clear is not offered at all.
    /// The connect path refuses one anyway -- this is so the choice is never
    /// presented as available in the first place.
    pub fn new(allow_insecure: bool) -> Self {
        Self::from_bookmark(
            &Bookmark::from_target("", &Target::new(Protocol::Sftp, "")),
            allow_insecure,
        )
        .with_editing(None)
    }

    /// A form populated from an existing bookmark.
    pub fn edit(bookmark: &Bookmark, allow_insecure: bool) -> Self {
        Self::from_bookmark(bookmark, allow_insecure).with_editing(Some(bookmark.name.clone()))
    }

    /// The protocols the choice field offers.
    ///
    /// **Every protocol is reachable from here**, which is the invariant the
    /// rest of the form rests on: `from_bookmark` looks the current one up in
    /// this list, so a protocol missing from it would be silently rewritten
    /// to whatever sits at index 0 the moment the form was saved.
    ///
    /// Two clauses keep that true. An insecure protocol the bookmark
    /// *already uses* stays on the list even when the setting is off --
    /// dropping it would leave the field showing `sftp` over a bookmark that
    /// says `ftp`, which is a silent edit made by a safety setting to the one
    /// field it is supposed to be strict about. It is shown, it can be
    /// changed, and opening it is still refused.
    ///
    /// And [`Protocol::Local`] is appended, though it is not in
    /// [`Protocol::ALL`]. It belongs here for the opposite reason to the
    /// others: a local pair needs no host and no credential, so there is
    /// nothing to connect to -- but `~/photos` against a mounted backup drive
    /// is still a pair of directories worth saving under a name, and the
    /// built-in `Local transfer` entry can only ever open at `$HOME`. Last,
    /// not first, matching where that entry sits in the connection list.
    fn offered(allow_insecure: bool, current: Protocol) -> Vec<Protocol> {
        Protocol::ALL
            .into_iter()
            .chain(std::iter::once(Protocol::Local))
            .filter(|protocol| allow_insecure || !protocol.is_insecure() || *protocol == current)
            .collect()
    }

    /// The protocol the form is currently set to.
    ///
    /// Read back out of the choice field rather than stored, so there is one
    /// answer rather than two that can disagree. The inverse of
    /// [`Self::offered`], and *not* [`Protocol::from_scheme`]: that one
    /// refuses `local` on purpose, because no URL may name it.
    pub fn protocol(&self) -> Protocol {
        let scheme = self.text(FieldId::Protocol);
        Protocol::ALL
            .into_iter()
            .chain(std::iter::once(Protocol::Local))
            .find(|p| p.scheme() == scheme)
            // The field is built from `offered`, so the name always matches
            // one of them; `sftp` is the default a new form opens on.
            .unwrap_or(Protocol::Sftp)
    }

    /// Whether the form describes a pair of directories on this machine.
    fn is_local(&self) -> bool {
        matches!(self.protocol(), Protocol::Local)
    }

    fn with_editing(mut self, editing: Option<String>) -> Self {
        self.editing = editing;
        self
    }

    fn from_bookmark(bookmark: &Bookmark, allow_insecure: bool) -> Self {
        let offered = Self::offered(allow_insecure, bookmark.protocol);
        let protocols: Vec<String> = offered.iter().map(|p| p.scheme().to_owned()).collect();
        let protocol_index = offered
            .iter()
            .position(|p| *p == bookmark.protocol)
            .unwrap_or(0);

        let auths: Vec<String> = AuthMethod::ALL
            .iter()
            .map(|a| a.name().to_owned())
            .collect();
        let auth_index = AuthMethod::ALL
            .iter()
            .position(|a| *a == bookmark.auth)
            .unwrap_or(0);

        // `off` leads, and is what an unset connection shows. Enter is the
        // most reflexive key there is, so the state you get without deciding
        // anything is the one where it does not transfer files.
        let default_syncs: Vec<String> = std::iter::once(NO_DEFAULT_SYNC.to_owned())
            .chain(SyncMode::ALL.iter().map(|m| m.name().to_owned()))
            .collect();
        let default_sync_index = bookmark
            .default_sync
            .and_then(|mode| default_syncs.iter().position(|name| name == mode.name()))
            .unwrap_or(0);

        let fields = vec![
            Field {
                id: FieldId::Name,
                label: "Name",
                value: Value::Text(TextInput::new(bookmark.name.clone())),
                placeholder: "required",
                hint: "What the bookmark list shows. The only thing shown when you open it.",
            },
            Field {
                id: FieldId::Protocol,
                label: "Protocol",
                value: Value::Choice {
                    options: protocols,
                    selected: protocol_index,
                },
                placeholder: "",
                hint: "sftp, scp, ftp, ftps, rclone and local work today; s3, smb and webdav \
                       do not yet.",
            },
            Field {
                id: FieldId::Host,
                label: "Host",
                value: Value::Text(TextInput::new(bookmark.host.clone())),
                placeholder: "required",
                hint: "A name from ~/.ssh/config works, and brings its settings with it.",
            },
            Field {
                id: FieldId::Port,
                label: "Port",
                value: Value::Text(TextInput::new(
                    bookmark.port.map(|p| p.to_string()).unwrap_or_default(),
                )),
                placeholder: "default for the protocol",
                hint: "Leave empty unless the server uses a non-standard port.",
            },
            Field {
                id: FieldId::Username,
                label: "Username",
                value: Value::Text(TextInput::new(
                    bookmark.username.clone().unwrap_or_default(),
                )),
                placeholder: "from ~/.ssh/config, then your login name",
                hint: "Leave empty to let ssh decide.",
            },
            Field {
                id: FieldId::Auth,
                label: "Auth",
                value: Value::Choice {
                    options: auths,
                    selected: auth_index,
                },
                placeholder: "",
                hint: "agent needs no secret at all, which is why it is the default.",
            },
            Field {
                id: FieldId::IdentityFile,
                label: "Key file",
                value: Value::Text(TextInput::new(
                    bookmark
                        .identity_file
                        .as_ref()
                        .map(|p| p.display().to_string())
                        .unwrap_or_default(),
                )),
                placeholder: "from ~/.ssh/config",
                hint: "Only for `key` auth. An agent-loaded key needs nothing here.",
            },
            Field {
                id: FieldId::RemotePath,
                label: "Remote path",
                value: Value::Text(TextInput::new(
                    bookmark
                        .remote_path
                        .as_ref()
                        .map(|p| p.display().to_string())
                        .unwrap_or_default(),
                )),
                placeholder: "your remote home directory",
                hint: "Opened in the right pane.",
            },
            Field {
                id: FieldId::LocalPath,
                label: "Local path",
                value: Value::Text(TextInput::new(
                    bookmark
                        .local_path
                        .as_ref()
                        .map(|p| p.display().to_string())
                        .unwrap_or_default(),
                )),
                placeholder: "the working directory",
                hint: "Opened in the left pane, and matched by zide auto-open.",
            },
            Field {
                id: FieldId::SyncProfile,
                label: "Sync profile",
                value: Value::Text(TextInput::new(
                    bookmark.sync_profile.clone().unwrap_or_default(),
                )),
                placeholder: "none",
                hint: "A [profiles.<name>] entry in config.toml.",
            },
            Field {
                id: FieldId::ArchiveDir,
                label: "Archive dir",
                value: Value::Text(TextInput::new(
                    bookmark
                        .archive_dir
                        .as_ref()
                        .map(|p| p.display().to_string())
                        .unwrap_or_default(),
                )),
                placeholder: "the [archive] dir in config.toml",
                hint: "Where archives of this connection's trees go. The list shows every store.",
            },
            Field {
                id: FieldId::Protect,
                label: "Protect",
                value: Value::Text(TextInput::new(
                    bookmark.protect.clone().unwrap_or_default().join(" "),
                )),
                placeholder: "only the [safety] protect list",
                hint: "Patterns this connection also refuses to write or delete, space separated.",
            },
            Field {
                id: FieldId::DefaultSync,
                label: "Enter syncs",
                value: Value::Choice {
                    options: default_syncs,
                    selected: default_sync_index,
                },
                placeholder: "",
                hint: "What Enter on a file runs -- on the marked files if any are marked.",
            },
            Field {
                id: FieldId::SyncBrowse,
                label: "Sync browsing",
                value: Value::Flag(bookmark.sync_browse),
                placeholder: "",
                hint: "Turn synchronized browsing on when this connection opens.",
            },
            Field {
                id: FieldId::RememberPassword,
                label: "Remember password",
                value: Value::Flag(bookmark.remember_password),
                placeholder: "",
                hint: "Store it in the system keyring. Only relevant for `password` auth.",
            },
        ];

        Self {
            fields,
            cursor: 0,
            editing: None,
            error: None,
            protect_source: bookmark.protect.clone().unwrap_or_default(),
        }
    }

    pub fn focused(&self) -> &Field {
        // The field list is never empty, and the cursor is clamped on every
        // move, so this cannot miss.
        &self.fields[self.cursor.min(self.fields.len() - 1)]
    }

    fn focused_mut(&mut self) -> &mut Field {
        let index = self.cursor.min(self.fields.len() - 1);
        &mut self.fields[index]
    }

    /// Move to the next *relevant* field, skipping the dimmed ones.
    ///
    /// An irrelevant field is shown rather than hidden, so that the rows do
    /// not jump around as the auth choice changes -- but it cannot be edited
    /// and nothing you type into it is used, so stopping the cursor there is
    /// a dead end the user has to press past. Skipping keeps the two
    /// behaviours consistent: dimmed means inert, for the cursor as well as
    /// for the value.
    ///
    /// If nothing in that direction is relevant the cursor stays put, which
    /// is what the clamp did before and keeps `Auth` reachable no matter
    /// which method is selected.
    pub fn move_cursor(&mut self, delta: isize) {
        if delta == 0 || self.fields.is_empty() {
            return;
        }
        let step = delta.signum();
        let last = (self.fields.len() - 1) as isize;

        // One relevant field per unit of `delta`, so holding a key still moves
        // at the rate the caller asked for rather than jumping the whole form.
        let mut cursor = self.cursor as isize;
        for _ in 0..delta.unsigned_abs() {
            let mut probe = cursor + step;
            while (0..=last).contains(&probe) && !self.is_relevant(self.fields[probe as usize].id) {
                probe += step;
            }
            if !(0..=last).contains(&probe) {
                break;
            }
            cursor = probe;
        }

        self.cursor = cursor as usize;
    }

    /// Whether typed characters currently go into the form.
    pub fn takes_text(&self) -> bool {
        self.focused().value.takes_text()
    }

    pub fn insert(&mut self, ch: char) {
        if let Value::Text(text) = &mut self.focused_mut().value {
            text.insert(ch);
        }
    }

    pub fn backspace(&mut self) {
        if let Value::Text(text) = &mut self.focused_mut().value {
            text.backspace();
        }
    }

    /// Delete forward, under the caret.
    pub fn delete(&mut self) {
        if let Value::Text(text) = &mut self.focused_mut().value {
            text.delete();
        }
    }

    /// What Left and Right do, which depends on what the row holds.
    ///
    /// On a text field they move the caret; on a choice or a flag they change
    /// the value. One key doing two things reads like a compromise and is not
    /// one: the arrows are the *only* keys a form can spare -- every printable
    /// key is literal text here -- and on a field with no choices to cycle
    /// they were previously doing nothing at all.
    pub fn horizontal(&mut self, forward: bool) {
        match &mut self.focused_mut().value {
            Value::Text(text) => {
                if forward {
                    text.right();
                } else {
                    text.left();
                }
            }
            value => value.cycle(forward),
        }
    }

    /// Caret to the start or the end of a text field. Nothing on the others,
    /// where there is no position to be at.
    pub fn caret_to_edge(&mut self, end: bool) {
        if let Value::Text(text) = &mut self.focused_mut().value {
            if end {
                text.end();
            } else {
                text.start();
            }
        }
    }

    pub fn cycle(&mut self, forward: bool) {
        self.focused_mut().value.cycle(forward);
    }

    fn text(&self, id: FieldId) -> &str {
        self.fields
            .iter()
            .find(|f| f.id == id)
            .map_or("", |f| f.value.as_text())
    }

    fn flag(&self, id: FieldId) -> bool {
        self.fields
            .iter()
            .find(|f| f.id == id)
            .is_some_and(|f| matches!(f.value, Value::Flag(true)))
    }

    /// What a row is called, which the protocol can change.
    ///
    /// `local` is the only case, and it is worth the indirection: both of
    /// this form's paths are then directories on this machine, so a row
    /// captioned `Remote path` over one of them is the same category error
    /// the pane captions were fixed for -- a pane that claimed to be remote
    /// while listing local files.
    pub fn label(&self, id: FieldId) -> &'static str {
        match id {
            FieldId::LocalPath if self.is_local() => "Left path",
            FieldId::RemotePath if self.is_local() => "Right path",
            _ => self.field(id).map_or("", |f| f.label),
        }
    }

    /// The one-line explanation under the cursor, likewise.
    pub fn hint(&self, id: FieldId) -> &'static str {
        match id {
            FieldId::LocalPath if self.is_local() => {
                "Opened in the left pane, and matched by zide auto-open."
            }
            FieldId::RemotePath if self.is_local() => {
                "Opened in the right pane. Both sides are on this machine."
            }
            // Said here rather than left to the dimming, because "why can I
            // not type a host" is the question the dimming raises.
            FieldId::Host | FieldId::Port | FieldId::Username | FieldId::Auth
                if self.is_local() =>
            {
                "A local pair has no host and no credential -- only two paths."
            }
            _ => self.field(id).map_or("", |f| f.hint),
        }
    }

    fn field(&self, id: FieldId) -> Option<&Field> {
        self.fields.iter().find(|f| f.id == id)
    }

    /// Whether a field is relevant given the protocol and the auth method.
    ///
    /// Irrelevant fields are dimmed rather than hidden: a form whose rows move
    /// around as you change a choice above them is disorienting, and the value
    /// is still there if you switch back.
    pub fn is_relevant(&self, id: FieldId) -> bool {
        // The protocol decides first, and for `local` it decides most of the
        // form: there is no server, so there is nothing to reach it by. This
        // is checked before the auth method because the auth *field* is one
        // of the rows it makes inert, and asking what a dimmed choice is set
        // to in order to dim something else is how a form contradicts itself.
        if self.is_local() {
            return !matches!(
                id,
                FieldId::Host
                    | FieldId::Port
                    | FieldId::Username
                    | FieldId::Auth
                    | FieldId::IdentityFile
                    | FieldId::RememberPassword
            );
        }

        let auth = AuthMethod::ALL
            .get(
                self.fields
                    .iter()
                    .find(|f| f.id == FieldId::Auth)
                    .and_then(|f| match &f.value {
                        Value::Choice { selected, .. } => Some(*selected),
                        _ => None,
                    })
                    .unwrap_or(0),
            )
            .copied()
            .unwrap_or_default();

        match id {
            FieldId::IdentityFile => matches!(auth, AuthMethod::Key),
            FieldId::RememberPassword => matches!(auth, AuthMethod::Password),
            _ => true,
        }
    }

    /// Validate and build a bookmark.
    pub fn to_bookmark(&self) -> Result<Bookmark, String> {
        let name = self.text(FieldId::Name).trim();
        if name.is_empty() {
            return Err("a connection needs a name".into());
        }
        // `BookmarkStore::add_builtins` drops any saved entry under this name
        // so the built-in one cannot be shadowed. Refusing it here is what
        // makes that a rule rather than a disappearance: saving used to
        // report success and then lose the connection on the next load.
        if name == Bookmark::LOCAL_TRANSFER {
            return Err(format!(
                "{} is the built-in local entry -- pick another name",
                Bookmark::LOCAL_TRANSFER
            ));
        }

        let protocol = self.protocol();

        // A local pair is the one connection with nothing to connect to, so
        // the fields that say how to reach a server are not merely optional
        // here -- they are dropped. Keeping a host that the form dimmed and
        // nothing reads would put a server in `bookmarks.toml` that this
        // bookmark never contacts.
        if matches!(protocol, Protocol::Local) {
            let mut target = Target::new(Protocol::Local, "");
            // Still read: for a local pair this is the right-hand pane, which
            // is the whole reason the entry is worth saving.
            target.remote_path = non_empty(self.text(FieldId::RemotePath)).map(PathBuf::from);

            let mut bookmark = Bookmark::from_target(name, &target);
            self.apply_common(&mut bookmark);
            return Ok(bookmark);
        }

        let host = self.text(FieldId::Host).trim();
        if host.is_empty() {
            return Err("a connection needs a host".into());
        }

        let port = match self.text(FieldId::Port).trim() {
            "" => None,
            raw => Some(
                raw.parse::<u16>()
                    .map_err(|_| format!("{raw:?} is not a port number"))?,
            ),
        };

        let auth = AuthMethod::ALL
            .iter()
            .find(|a| a.name() == self.text(FieldId::Auth))
            .copied()
            .unwrap_or_default();

        if matches!(auth, AuthMethod::Key) && self.text(FieldId::IdentityFile).trim().is_empty() {
            // Not fatal: ~/.ssh/config or the agent may supply it. Saved as-is
            // and the connect path reports it if nothing works.
            tracing::debug!("{name}: key auth with no identity file; relying on ssh config");
        }

        let mut target = Target::new(protocol, host);
        target.port = port;
        target.username = non_empty(self.text(FieldId::Username));
        target.auth = auth;
        target.identity_file = non_empty(self.text(FieldId::IdentityFile)).map(PathBuf::from);
        target.remote_path = non_empty(self.text(FieldId::RemotePath)).map(PathBuf::from);

        let mut bookmark = Bookmark::from_target(name, &target);
        self.apply_common(&mut bookmark);

        Ok(bookmark)
    }

    /// What the protect row saves.
    ///
    /// `None` and `Some(vec![])` both mean "adds nothing", so the empty row
    /// saves `None` and the key stays out of the file. See
    /// [`Self::protect_source`] for why an untouched row is handed back
    /// rather than re-split.
    fn protect(&self) -> Option<Vec<String>> {
        let text = self.text(FieldId::Protect);
        if text == self.protect_source.join(" ") {
            return Some(self.protect_source.clone()).filter(|list| !list.is_empty());
        }

        let patterns: Vec<String> = text.split_whitespace().map(str::to_owned).collect();
        Some(patterns).filter(|list| !list.is_empty())
    }

    /// Fill in the fields that mean the same thing for every protocol.
    ///
    /// Shared by both arms of [`Self::to_bookmark`] rather than duplicated,
    /// because a field added to one arm and not the other would be a field
    /// that silently does nothing for `local` -- or for everything else.
    fn apply_common(&self, bookmark: &mut Bookmark) {
        bookmark.local_path = non_empty(self.text(FieldId::LocalPath)).map(PathBuf::from);
        bookmark.sync_profile = non_empty(self.text(FieldId::SyncProfile));
        bookmark.archive_dir = non_empty(self.text(FieldId::ArchiveDir)).map(PathBuf::from);
        bookmark.protect = self.protect();
        // `from_name` returns `None` for "off", which is the same `None` an
        // unset connection has -- so the two states cannot drift apart.
        bookmark.default_sync = SyncMode::from_name(self.text(FieldId::DefaultSync));
        bookmark.sync_browse = self.flag(FieldId::SyncBrowse);
        // Never for a local pair: there is no password to remember, and a
        // keyring entry nothing will ever read is worse than none.
        bookmark.remember_password = !self.is_local() && self.flag(FieldId::RememberPassword);
    }
}

impl Default for ConnectionForm {
    /// Secure protocols only, like the setting it mirrors.
    fn default() -> Self {
        Self::new(false)
    }
}

fn non_empty(text: &str) -> Option<String> {
    let trimmed = text.trim();
    (!trimmed.is_empty()).then(|| trimmed.to_owned())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn set(form: &mut ConnectionForm, id: FieldId, text: &str) {
        let field = form.fields.iter_mut().find(|f| f.id == id).unwrap();
        field.value = Value::Text(TextInput::new(text));
    }

    fn choose(form: &mut ConnectionForm, id: FieldId, wanted: &str) {
        let field = form.fields.iter_mut().find(|f| f.id == id).unwrap();
        if let Value::Choice { options, selected } = &mut field.value {
            *selected = options.iter().position(|o| o == wanted).unwrap();
        } else {
            panic!("{id:?} is not a choice field");
        }
    }

    /// Left and Right have to keep working on a choice field, where there is
    /// no caret and they are the only way to change the value.
    #[test]
    fn the_arrows_still_cycle_a_choice_field() {
        let mut form = ConnectionForm::new(false);
        form.cursor = form
            .fields
            .iter()
            .position(|f| f.id == FieldId::Protocol)
            .unwrap();

        let before = form.focused().value.as_text().to_owned();
        form.horizontal(true);
        assert_ne!(form.focused().value.as_text(), before);

        form.horizontal(false);
        assert_eq!(form.focused().value.as_text(), before);
    }

    /// And on a text field they must move the caret instead of doing nothing,
    /// which is what cycling a text field amounted to.
    #[test]
    fn the_arrows_move_the_caret_on_a_text_field() {
        let mut form = ConnectionForm::new(false);
        form.cursor = form
            .fields
            .iter()
            .position(|f| f.id == FieldId::Name)
            .unwrap();

        for ch in "box".chars() {
            form.insert(ch);
        }
        form.horizontal(false);
        form.insert('!');

        assert_eq!(form.focused().value.as_text(), "bo!x");

        form.caret_to_edge(false);
        form.insert('>');
        assert_eq!(form.focused().value.as_text(), ">bo!x");

        form.caret_to_edge(true);
        form.insert('<');
        assert_eq!(form.focused().value.as_text(), ">bo!x<");
    }

    #[test]
    fn a_new_form_defaults_to_sftp_and_agent_auth() {
        let form = ConnectionForm::new(false);
        let bookmark = {
            let mut f = form.clone();
            set(&mut f, FieldId::Name, "www");
            set(&mut f, FieldId::Host, "box");
            f.to_bookmark().unwrap()
        };

        assert_eq!(bookmark.protocol, Protocol::Sftp);
        assert_eq!(
            bookmark.auth,
            AuthMethod::Agent,
            "the default should be the method that needs no secret"
        );
        assert!(form.editing.is_none());
    }

    #[test]
    fn editing_a_bookmark_populates_every_field() {
        let mut target = Target::new(Protocol::Scp, "box.example.com");
        target.port = Some(2222);
        target.username = Some("deploy".into());
        target.auth = AuthMethod::Key;
        target.identity_file = Some(PathBuf::from("/home/greg/.ssh/id_ed25519"));
        target.remote_path = Some(PathBuf::from("/var/www"));

        let mut original = Bookmark::from_target("prod", &target);
        original.local_path = Some(PathBuf::from("/home/greg/proj"));
        original.sync_profile = Some("deploy".into());
        original.sync_browse = true;

        let form = ConnectionForm::edit(&original, false);
        assert_eq!(form.editing.as_deref(), Some("prod"));
        assert_eq!(
            form.to_bookmark().unwrap(),
            original,
            "a form opened on a bookmark and saved unchanged must round-trip"
        );
    }

    #[test]
    fn a_name_is_required() {
        let mut form = ConnectionForm::new(false);
        set(&mut form, FieldId::Host, "box");
        assert!(form.to_bookmark().unwrap_err().contains("name"));
    }

    #[test]
    fn a_host_is_required() {
        let mut form = ConnectionForm::new(false);
        set(&mut form, FieldId::Name, "www");
        assert!(form.to_bookmark().unwrap_err().contains("host"));
    }

    #[test]
    fn whitespace_only_values_count_as_empty() {
        let mut form = ConnectionForm::new(false);
        set(&mut form, FieldId::Name, "   ");
        set(&mut form, FieldId::Host, "box");
        assert!(form.to_bookmark().is_err());
    }

    #[test]
    fn a_bad_port_is_reported_rather_than_dropped() {
        let mut form = ConnectionForm::new(false);
        set(&mut form, FieldId::Name, "www");
        set(&mut form, FieldId::Host, "box");
        set(&mut form, FieldId::Port, "not-a-port");

        let err = form.to_bookmark().unwrap_err();
        assert!(err.contains("not-a-port"), "{err}");
    }

    #[test]
    fn an_empty_port_means_the_protocol_default() {
        let mut form = ConnectionForm::new(false);
        set(&mut form, FieldId::Name, "www");
        set(&mut form, FieldId::Host, "box");

        let bookmark = form.to_bookmark().unwrap();
        assert_eq!(bookmark.port, None);
        assert_eq!(bookmark.target().port_or_default(), 22);
    }

    #[test]
    fn text_fields_take_typed_characters() {
        let mut form = ConnectionForm::new(false);
        form.cursor = 0; // Name
        assert!(form.takes_text());

        for ch in "www".chars() {
            form.insert(ch);
        }
        assert_eq!(form.focused().value.as_text(), "www");

        form.backspace();
        assert_eq!(form.focused().value.as_text(), "ww");
    }

    fn at(form: &ConnectionForm, id: FieldId) -> usize {
        form.fields.iter().position(|f| f.id == id).unwrap()
    }

    /// Select an auth method by name, leaving the cursor on `Auth`.
    fn set_auth(form: &mut ConnectionForm, want: &str) {
        form.cursor = at(form, FieldId::Auth);
        for _ in 0..AuthMethod::ALL.len() {
            if form.focused().value.as_text() == want {
                return;
            }
            form.cycle(true);
        }
        panic!("no auth method named {want}");
    }

    /// A dimmed field is inert, so the cursor must not stop on it.
    ///
    /// Reported against a password connection, where `Key file` could still
    /// be selected and typed into even though nothing would read it.
    #[test]
    fn moving_down_skips_a_field_the_auth_method_makes_irrelevant() {
        let mut form = ConnectionForm::new(false);
        set_auth(&mut form, "password");

        assert!(
            !form.is_relevant(FieldId::IdentityFile),
            "key file is not used by password auth"
        );

        form.move_cursor(1);
        assert_eq!(
            form.focused().id,
            FieldId::RemotePath,
            "the cursor must step over `Key file`, not land on it"
        );
    }

    #[test]
    fn moving_up_skips_it_too() {
        let mut form = ConnectionForm::new(false);
        set_auth(&mut form, "password");
        form.cursor = at(&form, FieldId::RemotePath);

        form.move_cursor(-1);
        assert_eq!(form.focused().id, FieldId::Auth);
    }

    /// The mirror case: with key auth it is `remember password` that is inert.
    #[test]
    fn the_other_auth_method_skips_the_other_field() {
        let mut form = ConnectionForm::new(false);
        set_auth(&mut form, "key");

        assert!(!form.is_relevant(FieldId::RememberPassword));
        assert!(form.is_relevant(FieldId::IdentityFile));

        form.move_cursor(1);
        assert_eq!(
            form.focused().id,
            FieldId::IdentityFile,
            "key file is relevant here, so it is not skipped"
        );

        // It is also the last field, so moving down off the end holds rather
        // than wrapping onto something inert.
        form.cursor = at(&form, FieldId::SyncBrowse);
        form.move_cursor(1);
        assert_eq!(form.focused().id, FieldId::SyncBrowse);
    }

    /// Every field has to stay reachable under both auth methods, or the
    /// skipping would have made part of the form impossible to fill in.
    #[test]
    fn every_relevant_field_is_still_reachable_by_walking_down() {
        for method in ["password", "key", "agent"] {
            let mut form = ConnectionForm::new(false);
            set_auth(&mut form, method);

            form.cursor = 0;
            let mut seen = vec![form.focused().id];
            for _ in 0..form.fields.len() * 2 {
                form.move_cursor(1);
                if !seen.contains(&form.focused().id) {
                    seen.push(form.focused().id);
                }
            }

            for field in &form.fields {
                if form.is_relevant(field.id) {
                    assert!(
                        seen.contains(&field.id),
                        "{:?} is relevant under {method} auth but cannot be reached",
                        field.id
                    );
                }
            }
        }
    }

    /// A choice field must not swallow typed characters as text, or typing in
    /// one would silently do nothing.
    #[test]
    fn choice_fields_do_not_take_text() {
        let mut form = ConnectionForm::new(false);
        form.cursor = form
            .fields
            .iter()
            .position(|f| f.id == FieldId::Protocol)
            .unwrap();

        assert!(!form.takes_text());
        form.insert('x');
        assert_eq!(form.focused().value.as_text(), "sftp");
    }

    #[test]
    fn choices_cycle_both_ways_and_wrap() {
        let mut form = ConnectionForm::new(false);
        form.cursor = form
            .fields
            .iter()
            .position(|f| f.id == FieldId::Protocol)
            .unwrap();

        assert_eq!(form.focused().value.as_text(), "sftp");
        form.cycle(true);
        assert_eq!(form.focused().value.as_text(), "scp");

        form.cycle(false);
        assert_eq!(form.focused().value.as_text(), "sftp");

        // Wrapping backwards from the first lands on the last, which is the
        // one that is not a network.
        form.cycle(false);
        assert_eq!(form.focused().value.as_text(), "local");
    }

    #[test]
    fn flags_toggle() {
        let mut form = ConnectionForm::new(false);
        form.cursor = form
            .fields
            .iter()
            .position(|f| f.id == FieldId::SyncBrowse)
            .unwrap();

        assert_eq!(form.focused().value.as_text(), "no");
        form.cycle(true);
        assert_eq!(form.focused().value.as_text(), "yes");
        form.cycle(true);
        assert_eq!(form.focused().value.as_text(), "no");
    }

    /// The cursor must not run off either end.
    ///
    /// The far end is the last *relevant* field rather than the last index:
    /// with the default auth method `remember password` is dimmed, and the
    /// cursor no longer stops on a dimmed field.
    #[test]
    fn the_cursor_stops_at_the_ends() {
        let mut form = ConnectionForm::new(false);

        form.move_cursor(-5);
        assert_eq!(form.cursor, 0);

        form.move_cursor(999);
        let last_relevant = form
            .fields
            .iter()
            .rposition(|f| form.is_relevant(f.id))
            .unwrap();
        assert_eq!(form.cursor, last_relevant);
        assert!(form.is_relevant(form.focused().id));
    }

    /// Fields that do not apply to the chosen auth method are dimmed rather
    /// than hidden, so rows do not jump around as you cycle the choice.
    #[test]
    fn relevance_follows_the_auth_method() {
        let mut form = ConnectionForm::new(false);

        choose(&mut form, FieldId::Auth, "agent");
        assert!(!form.is_relevant(FieldId::IdentityFile));
        assert!(!form.is_relevant(FieldId::RememberPassword));

        choose(&mut form, FieldId::Auth, "key");
        assert!(form.is_relevant(FieldId::IdentityFile));
        assert!(!form.is_relevant(FieldId::RememberPassword));

        choose(&mut form, FieldId::Auth, "password");
        assert!(!form.is_relevant(FieldId::IdentityFile));
        assert!(form.is_relevant(FieldId::RememberPassword));

        // Always-relevant fields stay so.
        assert!(form.is_relevant(FieldId::Host));
    }

    /// The local path is the field termscp does not have, so it is checked
    /// explicitly rather than only via the round-trip test.
    #[test]
    fn the_local_path_survives_a_save() {
        let mut form = ConnectionForm::new(false);
        set(&mut form, FieldId::Name, "www");
        set(&mut form, FieldId::Host, "box");
        set(&mut form, FieldId::LocalPath, "/home/greg/proj");

        let bookmark = form.to_bookmark().unwrap();
        assert_eq!(bookmark.local_path, Some(PathBuf::from("/home/greg/proj")));
    }

    /// The override is per connection, so it has to survive the form that
    /// edits one -- and an empty box has to mean "use the configured store"
    /// rather than an empty path.
    #[test]
    fn an_archive_directory_survives_a_save_and_an_empty_one_means_the_default() {
        let mut form = ConnectionForm::new(false);
        set(&mut form, FieldId::Name, "www");
        set(&mut form, FieldId::Host, "box");
        set(&mut form, FieldId::ArchiveDir, "/mnt/keep/archives");

        let bookmark = form.to_bookmark().unwrap();
        assert_eq!(
            bookmark.archive_dir,
            Some(PathBuf::from("/mnt/keep/archives"))
        );

        set(&mut form, FieldId::ArchiveDir, "   ");
        assert_eq!(form.to_bookmark().unwrap().archive_dir, None);
    }

    /// The protect row is the one place a connection's rails can be lost by
    /// accident: open the form to change a port, save, and a list you never
    /// looked at is gone. So it round-trips, and an empty row means "adds
    /// nothing" rather than "a pattern that is the empty string".
    #[test]
    fn protect_patterns_survive_a_save_and_an_empty_row_adds_nothing() {
        let mut form = ConnectionForm::new(false);
        set(&mut form, FieldId::Name, "www");
        set(&mut form, FieldId::Host, "box");
        set(&mut form, FieldId::Protect, "www/.htaccess robots.txt");

        let bookmark = form.to_bookmark().unwrap();
        assert_eq!(
            bookmark.protect,
            Some(vec!["www/.htaccess".to_owned(), "robots.txt".to_owned()])
        );

        set(&mut form, FieldId::Protect, "   ");
        assert_eq!(form.to_bookmark().unwrap().protect, None);
    }

    /// Editing any other field must not rewrite this one -- which is the
    /// whole reason the form keeps the list it was given. A pattern with a
    /// space in it cannot be typed into a space-separated row, but it can
    /// exist in the file, and opening the form to change the port is not
    /// consent to drop it.
    #[test]
    fn a_pattern_with_a_space_survives_an_edit_to_another_field() {
        let mut saved = Bookmark::from_target("www", &Target::new(Protocol::Sftp, "box"));
        saved.protect = Some(vec!["My Documents/*.kdbx".to_owned()]);

        let mut form = ConnectionForm::edit(&saved, false);
        set(&mut form, FieldId::Port, "2222");

        assert_eq!(form.to_bookmark().unwrap().protect, saved.protect);
    }

    #[test]
    fn every_field_has_a_hint() {
        for field in ConnectionForm::new(false).fields {
            assert!(
                !field.hint.is_empty(),
                "{:?} has no hint, so the form cannot explain it",
                field.id
            );
        }
    }

    // ── Local connections ────────────────────────────────────────────────

    /// A form set to `local`, as the UI would leave it.
    fn local_form() -> ConnectionForm {
        let mut form = ConnectionForm::new(false);
        choose(&mut form, FieldId::Protocol, "local");
        form
    }

    /// The protocol that is not a network still has to be pickable, or a pair
    /// of directories on this machine can only be saved by hand-editing TOML.
    #[test]
    fn local_is_offered_in_the_form_but_still_has_no_url() {
        let form = ConnectionForm::new(false);
        let Value::Choice { options, .. } = &form.fields[at(&form, FieldId::Protocol)].value else {
            panic!("the protocol row is a choice field");
        };
        assert!(options.contains(&"local".to_string()), "{options:?}");
        assert_eq!(
            options.last().unwrap(),
            "local",
            "offered last: {options:?}"
        );

        // The form offering it must not make `local://` parse.
        assert_eq!(Protocol::from_scheme("local"), None);
    }

    /// The case that sent this change: a local pair has no server, so
    /// demanding a host would make the protocol unsaveable.
    #[test]
    fn a_local_connection_needs_no_host() {
        let mut form = local_form();
        set(&mut form, FieldId::Name, "Delta Gear publish");
        set(&mut form, FieldId::LocalPath, "/srv/sandbox");
        set(&mut form, FieldId::RemotePath, "/srv/www");

        let bookmark = form.to_bookmark().expect("a local pair needs no host");
        assert_eq!(bookmark.protocol, Protocol::Local);
        assert_eq!(bookmark.host, "");
        assert_eq!(bookmark.local_path, Some(PathBuf::from("/srv/sandbox")));
        assert_eq!(bookmark.remote_path, Some(PathBuf::from("/srv/www")));
    }

    /// Both paths are what a local bookmark is *for*, so both have to survive
    /// a save -- `remote_path` is the right-hand pane here, not a server's.
    #[test]
    fn a_local_connection_keeps_both_paths_and_drops_the_server_fields() {
        let mut form = local_form();
        set(&mut form, FieldId::Name, "publish");
        set(&mut form, FieldId::LocalPath, "/srv/sandbox");
        set(&mut form, FieldId::RemotePath, "/srv/www");
        // Typed while the protocol was still sftp, then dimmed by switching.
        set(&mut form, FieldId::Host, "box.example.com");
        set(&mut form, FieldId::Port, "2222");
        set(&mut form, FieldId::Username, "deploy");
        choose(&mut form, FieldId::Auth, "password");

        let bookmark = form.to_bookmark().unwrap();
        assert_eq!(bookmark.host, "", "a dimmed host must not reach the file");
        assert_eq!(bookmark.port, None);
        assert_eq!(bookmark.username, None);
        assert_eq!(bookmark.auth, AuthMethod::default());
        assert!(
            !bookmark.remember_password,
            "there is no password to remember"
        );
    }

    /// An invalid port typed under sftp must not block a save once the
    /// protocol is local, where no port is read at all.
    #[test]
    fn a_local_connection_ignores_an_unparsable_port() {
        let mut form = local_form();
        set(&mut form, FieldId::Name, "publish");
        set(&mut form, FieldId::Port, "not-a-port");

        assert!(form.to_bookmark().is_ok());
    }

    #[test]
    fn the_server_fields_are_inert_for_a_local_connection() {
        let form = local_form();

        for id in [
            FieldId::Host,
            FieldId::Port,
            FieldId::Username,
            FieldId::Auth,
            FieldId::IdentityFile,
            FieldId::RememberPassword,
        ] {
            assert!(!form.is_relevant(id), "{id:?} has no meaning for local");
        }
        for id in [
            FieldId::Name,
            FieldId::Protocol,
            FieldId::RemotePath,
            FieldId::LocalPath,
            FieldId::SyncProfile,
            FieldId::DefaultSync,
            FieldId::SyncBrowse,
        ] {
            assert!(form.is_relevant(id), "{id:?} is still used by local");
        }
    }

    /// Dimmed means the cursor steps over it, so `Protocol` has to lead
    /// straight to the paths rather than through five dead rows.
    #[test]
    fn the_cursor_steps_from_the_protocol_to_the_paths() {
        let mut form = local_form();
        form.cursor = at(&form, FieldId::Protocol);

        form.move_cursor(1);
        assert_eq!(form.focused().id, FieldId::RemotePath);
    }

    /// Two panes of local files must not be captioned `Remote path`: that is
    /// the category error the pane captions were fixed for.
    #[test]
    fn local_renames_the_two_path_rows() {
        let form = local_form();
        assert_eq!(form.label(FieldId::LocalPath), "Left path");
        assert_eq!(form.label(FieldId::RemotePath), "Right path");

        let remote = ConnectionForm::new(false);
        assert_eq!(remote.label(FieldId::LocalPath), "Local path");
        assert_eq!(remote.label(FieldId::RemotePath), "Remote path");
    }

    /// Every row still explains itself under either protocol, including the
    /// ones `local` dims -- the dimming is what raises the question.
    #[test]
    fn every_field_has_a_hint_for_a_local_connection() {
        let form = local_form();
        for field in &form.fields {
            assert!(
                !form.hint(field.id).is_empty(),
                "{:?} has no hint over local",
                field.id
            );
        }
    }

    /// The built-in entry is added by name after every load, so a saved
    /// bookmark under that name would vanish on the next launch. It is
    /// refused at the form instead of disappearing after a success message.
    #[test]
    fn the_built_in_name_is_refused() {
        let mut form = local_form();
        set(&mut form, FieldId::Name, Bookmark::LOCAL_TRANSFER);

        let err = form.to_bookmark().unwrap_err();
        assert!(err.contains(Bookmark::LOCAL_TRANSFER), "{err}");
    }

    /// The form must never rewrite the protocol it was opened on. It used to:
    /// a protocol missing from the offered list fell back to index 0, so
    /// opening a `local` bookmark and pressing save turned it into sftp.
    #[test]
    fn opening_a_bookmark_never_rewrites_its_protocol() {
        for protocol in Protocol::ALL.into_iter().chain([Protocol::Local]) {
            for allow_insecure in [false, true] {
                let mut original =
                    Bookmark::from_target("entry", &Target::new(protocol, "box.example.com"));
                if matches!(protocol, Protocol::Local) {
                    original.host = String::new();
                }

                let form = ConnectionForm::edit(&original, allow_insecure);
                assert_eq!(
                    form.to_bookmark().unwrap().protocol,
                    protocol,
                    "{protocol} was rewritten (allow_insecure = {allow_insecure})"
                );
            }
        }
    }
}
