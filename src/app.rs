//! Application state and the action dispatch.
//!
//! Nothing here looks at raw key events. The event loop turns a key press
//! into an [`Action`] using the keymap for the current [`Mode`], and this
//! module decides what that action does. The one exception is text input,
//! which [`Mode::takes_text_input`] routes to the overlay as characters --
//! otherwise typing a password would run commands.

use std::{
    collections::HashSet,
    fs,
    path::{Path, PathBuf},
    sync::{mpsc, Arc},
    thread,
    time::{Duration, Instant},
};

use chrono::{DateTime, Utc};

use crate::{
    archive::{self, Store as ArchiveStore},
    bookmarks::{secrets, Bookmark, BookmarkStore},
    browser::{
        sync_browse::{self, Followed},
        union::{self, UnionRow},
        Pane, Side,
    },
    config::{Config, Executor, Palette, PaneSide, SyncMode, Watch},
    connection::{AuthMethod, Protocol, Secret},
    integrations::zide,
    keys::{Action, Keymaps, Mode, ModifiedKey},
    sync::{
        audit, bisync, delegate, diff,
        executor::{Outcome, Report},
        filters::Filters,
        plan::{Action as PlanAction, Plan, Resolution, Section, Side as PlanSide},
        progress,
        safety::{self, DeletePolicy},
        state::{Record, Snapshot},
        transfer::{Settings as TransferSettings, State as TransferState, Transfer},
        watch,
    },
    ui::{confirm, form::ConnectionForm, hint, text_input::TextInput, HitMap, Target},
    vfs::{ftp, hostkey::HostKey, rclone, ssh, Entry, LocalFs, Vfs, VfsError, WriteMetadata},
};

/// What is on top of the browser, if anything.
///
/// The active [`Mode`] is derived from this rather than stored separately, so
/// the keymap in effect and what is on screen cannot disagree.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Overlay {
    None,
    /// The help screen, generated from the live keymap.
    Help {
        scroll: usize,
    },
    /// A single-line text prompt.
    Prompt(Prompt),
    /// A yes/no question, used by `sync_browse.on_missing = "ask"`.
    Question(Question),
}

impl Overlay {
    /// Whether this overlay covers the middle of the screen.
    ///
    /// What it decides is dimming: a window over the panes wants the panes
    /// muted behind it, or its border and theirs compete in the same colour.
    /// A prompt that lives on the status line wants the opposite -- a search
    /// is *read against* the listing it is filtering, and dimming that would
    /// hide the thing being searched.
    ///
    /// Separate from "owns the keyboard", which every overlay does, and from
    /// "swallows clicks", which every overlay also does.
    pub const fn is_modal(&self) -> bool {
        match self {
            Self::None => false,
            Self::Help { .. } | Self::Question(_) => true,
            Self::Prompt(prompt) => prompt.kind.is_secret(),
        }
    }
}

/// A text prompt and what to do with what is typed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Prompt {
    pub kind: PromptKind,
    /// Editable, caret and all -- the same type the connection form's fields
    /// use. A prompt is where you retype a filename you nearly had right, so
    /// an append-only box is at its most annoying here.
    pub input: TextInput,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PromptKind {
    /// Incremental search within the focused pane.
    Search,
    /// Filter the bookmark list.
    FilterBookmarks,
    /// A password for a connection.
    ///
    /// Carries the bookmark name so that the prompt can say which connection
    /// it is for -- the whole point of the open screen being just a name.
    Password { bookmark: String },

    /// A name for a file to create in the focused pane.
    NewFile,
    /// A name for a directory to create in the focused pane.
    NewDir,
    /// A new name for `from`, which the prompt opens pre-filled with.
    Rename { from: String },
    /// Octal permission bits for `name`, pre-filled with what it has now.
    Chmod { name: String },

    /// Why a tree is being archived, asked before the copy starts.
    ///
    /// Asked first rather than afterwards because the answer is the reason
    /// you are archiving at all, and it is already in your head at the
    /// moment you press the key. An archive whose note is "I will fill that
    /// in later" is the folder-name practice this feature replaces.
    ArchiveNote { pane: usize, root: String },
    /// A correction to an archive's note, pre-filled with the old one.
    ///
    /// Carries the store as well as the id, because the two together are
    /// what names an archive: a bookmark may keep its archives somewhere of
    /// its own, and two stores can hold the same id -- the same tree archived
    /// in the same second under two connections.
    EditArchiveNote { store: PathBuf, id: String },
}

impl PromptKind {
    pub fn label(&self) -> String {
        match self {
            Self::Search | Self::FilterBookmarks => "/".into(),
            Self::Password { bookmark } => format!("password for {bookmark}: "),
            Self::NewFile => "new file: ".into(),
            Self::NewDir => "new directory: ".into(),
            Self::Rename { from } => format!("rename {from} to: "),
            Self::Chmod { name } => format!("mode for {name}: "),
            // Short, because these are drawn in a box whose title and
            // subject line already say what is being named. The label is
            // what a status line would have shown, and is kept only so that
            // a keymap which somehow reaches one outside the archive screen
            // still asks a sensible question.
            Self::ArchiveNote { .. } => "note: ".into(),
            Self::EditArchiveNote { .. } => "note: ".into(),
        }
    }

    /// What is being asked for, as the popup's title.
    ///
    /// Only the secret kinds are ever drawn as a window, but every kind
    /// answers rather than the renderer matching on the variant -- so a
    /// passphrase prompt arriving later gets a title by construction instead
    /// of by somebody remembering to extend a `match` in `ui`.
    pub const fn title(&self) -> &'static str {
        match self {
            Self::Search => "search",
            Self::FilterBookmarks => "filter",
            Self::Password { .. } => "password",
            Self::NewFile => "new file",
            Self::NewDir => "new directory",
            Self::Rename { .. } => "rename",
            Self::Chmod { .. } => "permissions",
            Self::ArchiveNote { .. } => "what is this archive for?",
            Self::EditArchiveNote { .. } => "what is this archive for?",
        }
    }

    /// Who it is being asked on behalf of, drawn above the input.
    ///
    /// `None` for the prompts that have no subject, which is also why the
    /// popup measures its height rather than assuming the line is there.
    pub fn subject(&self) -> Option<&str> {
        match self {
            Self::Search | Self::FilterBookmarks | Self::NewFile | Self::NewDir => None,
            Self::Password { bookmark } => Some(bookmark),
            Self::Rename { from } => Some(from),
            Self::Chmod { name } => Some(name),
            Self::ArchiveNote { root, .. } => Some(root),
            Self::EditArchiveNote { id, .. } => Some(id),
        }
    }

    /// Whether what is typed should be hidden.
    ///
    /// This is also what decides between the two prompt renderings: a secret
    /// gets the window, everything else keeps the status line. The two
    /// questions have the same answer for the same reason -- a prompt worth
    /// masking is one that has stopped the application to ask.
    pub const fn is_secret(&self) -> bool {
        matches!(self, Self::Password { .. })
    }

    /// Whether this is an archive note, which the archive screen draws
    /// itself rather than leaving to the status line.
    pub const fn is_note(&self) -> bool {
        matches!(
            self,
            Self::ArchiveNote { .. } | Self::EditArchiveNote { .. }
        )
    }
}

/// An editor the event loop has been asked to run.
///
/// `App` cannot run it itself. The editor is a terminal program and lazysync
/// is holding the terminal -- raw mode, alternate screen -- so somebody has
/// to give it back first, and that somebody is `tui`, which is the only
/// module that knows what a terminal is. So `App` does the halves it can
/// (work out the command, fetch the file) and leaves this behind; the loop
/// runs it and calls [`App::finish_edit`].
///
/// The same split as `announce_work`/`act`, for the same reason.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EditRequest {
    /// Program and arguments, with the path already appended.
    pub command: Vec<String>,
    /// The file the editor will open. A local file is edited where it lies;
    /// for a remote one this is a temporary copy.
    pub local: PathBuf,
    /// Where it came from, when that is not [`Self::local`].
    pub origin: Option<EditOrigin>,
    /// Size and mtime as fetched, so an editor that changed nothing causes
    /// no upload and no new mtime on the server.
    pub before: (u64, Option<DateTime<Utc>>),
}

/// What pressing the edit key turned out to mean.
///
/// Two outcomes rather than one because `[editor] text_only` routes by what
/// the file *is*: text goes to the editor, anything else to whatever the
/// desktop opens it with. The decision is made in one place and returned,
/// rather than each branch acting, so that nothing has happened yet when
/// the caller is still deciding what to report.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum EditPlan {
    /// Run this, then write the result back.
    Edit(EditRequest),
    /// Hand it to the system handler and forget it.
    Desktop {
        path: PathBuf,
        name: String,
        /// Whether `path` is a throwaway copy rather than the real file,
        /// which changes both what is said and whether it is writable.
        fetched: bool,
    },
}

/// The remote half of an [`EditRequest`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EditOrigin {
    pub pane: usize,
    pub path: PathBuf,
    pub name: String,
    /// What the remote file looked like when it was fetched, so the upload
    /// can refuse if somebody else has written to it since.
    pub remote_before: (u64, Option<DateTime<Utc>>),
    /// The directory holding the temporary copy, removed when the edit ends
    /// however it ends.
    pub scratch: PathBuf,
}

/// A yes/no question, and what each answer does.
///
/// Both answers act. Declining still has to leave the panes coupled -- if "no"
/// merely dismissed the dialog, synchronized browsing would desync silently,
/// which is the failure this whole design is built to avoid.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Question {
    pub text: String,
    pub on_yes: Pending,
    pub on_no: Pending,
    /// Which button is selected. Always starts on [`Answer::No`].
    pub answer: Answer,
}

impl Question {
    /// Ask, selecting "no".
    ///
    /// The selection is not a parameter. Every question lazysync asks guards
    /// something that cannot be undone from the dialog -- closing a
    /// connection, deleting a bookmark, applying a plan -- so the answer the
    /// window opens on is the one that does the least, and a caller cannot
    /// decide otherwise.
    pub fn new(text: impl Into<String>, on_yes: Pending, on_no: Pending) -> Self {
        Self {
            text: text.into(),
            on_yes,
            on_no,
            answer: Answer::No,
        }
    }
}

/// Which button of a [`Question`] is selected.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Answer {
    Yes,
    No,
}

impl Answer {
    /// The other one. Two buttons, so "next" and "previous" are the same move.
    pub const fn other(self) -> Self {
        match self {
            Self::Yes => Self::No,
            Self::No => Self::Yes,
        }
    }
}

/// Work deferred until the user answers.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Pending {
    /// Create a directory in the pane at this index, then move there.
    CreateDir { pane: usize, path: PathBuf },
    /// Stand on the path as a ghost instead of creating it.
    GhostAt { pane: usize, path: PathBuf },
    /// Delete a saved connection, and forget any stored password with it.
    DeleteBookmark { name: String },
    /// Drop the keyring entry for this connection and open it again, which
    /// now has to ask. Answered by the user, never taken on their behalf:
    /// see the question in [`App::finish_open`].
    ForgetPassword { name: String },
    /// Record the pending host key, then carry on opening the connection.
    TrustHostKey,
    /// Apply the plan under review, after a second confirmation.
    ApplyPlan,
    /// Close the open connection and return to the connection list.
    LeaveConnection,
    /// Delete these entries from the pane at this index.
    ///
    /// The names are captured when the question is asked rather than looked
    /// up again when it is answered: the answer arrives one keystroke later,
    /// and resolving "whatever is selected now" at that point would delete
    /// something other than what the dialog named.
    DeleteEntries { pane: usize, names: Vec<String> },
    /// Delete this archive: the copy and the note together.
    ///
    /// The id is captured when the dialog opens rather than read back from
    /// the cursor when it is answered, for the reason `DeleteEntries` gives:
    /// the answer arrives a keystroke later, and resolving "whatever is
    /// selected now" at that point removes something the question never
    /// named.
    DeleteArchive { store: PathBuf, id: String },
    /// Let this row through `safety.protect`, for this plan only.
    ///
    /// Carries the path rather than the row index, for the reason
    /// `DeleteEntries` gives and one more: the question quotes the path, and
    /// the thing that gets overridden has to be the thing that was named.
    /// An index would still be correct here -- nothing reorders the rows
    /// between the question and the answer -- which is exactly the kind of
    /// assumption that stops being true without anybody noticing.
    OverrideProtect { path: PathBuf },
    /// Nothing. The answer was "no" and no has no side effect.
    Nothing,
}

/// Which screen is in front.
///
/// Deliberately not a stack of arbitrary depth: there are three places to be,
/// and each knows where it returns to. A general stack would allow states like
/// a form on top of a form, which nothing here wants.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Screen {
    /// The saved connections. What lazysync opens on, and deliberately free of
    /// connection details -- those live only in the form.
    Bookmarks,
    /// The dual-pane browser.
    Browser,
    /// Adding or editing a connection.
    Form,
    /// Reviewing a sync plan before it is applied.
    Confirm,
    /// Applying a plan, with progress.
    Transfer,
    /// The audit log: what previous runs actually did.
    Log,
    /// The archives: kept copies of a tree, each with its note.
    Archives,
}

/// Everything the UI draws and the event loop mutates.
pub struct App {
    pub config: Config,
    pub keymaps: Keymaps,
    pub palette: Palette,

    pub panes: [Pane; 2],
    /// Index of the focused pane: 0 is local, 1 is remote.
    pub focus: usize,

    pub sync_browse: bool,
    pub union_view: bool,
    /// Shared cursor for union view, where both panes show the same rows.
    pub union_cursor: usize,
    /// Set when the panes could not be kept in step and the user should know.
    pub desynced: bool,

    pub overlay: Overlay,
    /// The status line message, cleared by the next action that sets one.
    pub status: String,

    /// How loudly to say it.
    ///
    /// Reset to [`StatusKind::Note`] at the top of every action, so a
    /// handler opts into prominence for the message it is about to set and
    /// cannot leave a stale colour behind for the next one. That is why this
    /// is a second field rather than part of the message: eighty-odd places
    /// assign a plain status, and all of them stay correct by doing nothing.
    pub status_kind: StatusKind,
    pub should_quit: bool,

    // ── Screens ──────────────────────────────────────────────────────────
    pub screen: Screen,

    /// Saved connections and recents.
    pub store: BookmarkStore,
    /// Cursor in the bookmark list.
    pub bookmark_cursor: usize,
    /// Substring filter on the bookmark list, from `/`.
    pub bookmark_filter: String,

    /// The connection form, while [`Screen::Form`] is in front.
    pub form: Option<ConnectionForm>,

    /// The sync plan under review, while [`Screen::Confirm`] is in front.
    pub plan: Option<Plan>,
    /// Cursor in the confirmation window's flattened heading-and-row list.
    pub plan_cursor: usize,
    /// Sections currently folded shut.
    pub folded: Vec<Section>,
    /// Which way the plan under review would move files.
    ///
    /// `pub(crate)` so the window's own tests can render a plan as each mode:
    /// what it says about deletions depends on this, and the alternative is a
    /// setter that exists only for tests.
    pub(crate) plan_mode: SyncMode,
    /// The pair a bisync plan belongs to: the local root and the remote's
    /// display form. Kept so the snapshot can be written against the same key
    /// it was read with, even if a pane has since moved.
    bisync_snapshot: Option<(PathBuf, String)>,
    /// The tree being watched, if watch mode is on.
    pub watcher: Option<watch::Watcher>,

    /// A watch on each local pane's current directory, so the rows on screen
    /// keep describing the files that are there.
    ///
    /// A listing is read once, when the pane arrives. Everything that changes
    /// a file *through* lazysync re-reads it afterwards -- an edit, a rename,
    /// a transfer -- but a file written by something else does not, and the
    /// row then keeps a size and a time that stopped being true. Reported
    /// against exactly that: a file saved in an editor in another window,
    /// still showing its old size minutes later.
    ///
    /// Local panes only. The question "has this changed" is free over inotify
    /// and is a round trip over a network, so the remote side keeps its
    /// listing until something re-reads it -- a sync, a navigation, or the
    /// refresh key.
    local_watch: [Option<watch::Watcher>; 2],
    /// Which engine the run in flight is using, for the audit log.
    transfer_engine: &'static str,
    /// The audit log, read when the viewer opens rather than kept live: a
    /// log is appended to by other processes too, and a cached copy would go
    /// stale in the one place staleness is confusing.
    pub audit_entries: Vec<crate::sync::audit::Entry>,
    pub log_cursor: usize,

    /// The archives, newest first, as of the last time the screen was opened.
    pub archives: Vec<archive::Meta>,
    pub archive_cursor: usize,
    /// Whether a human reviewed the plan in flight. False for watch mode's
    /// unattended syncs, which is the distinction the log exists to record.
    transfer_confirmed: bool,

    /// What the last applied run actually did.
    ///
    /// Needed by the bisync snapshot, which must record only the paths that
    /// genuinely reached agreement -- claiming one that failed would have the
    /// next run read the remaining difference as a fresh edit.
    last_report: Option<Report>,

    /// The transfer in flight, stepped by the main loop between frames.
    pub transfer: Option<Transfer>,

    /// Name of the sync profile the open connection references, if any.
    ///
    /// Set when a bookmark opens. It decides the exclude rules and the
    /// default direction, so a `[profiles.deploy]` entry is not just
    /// documentation for the headless path.
    pub active_profile: Option<String>,

    /// The open connection's `default_sync`, which is what Enter on a file
    /// runs. `None` leaves Enter doing nothing to files, which is the
    /// default; see [`crate::bookmarks::Bookmark::default_sync`].
    pub default_sync: Option<SyncMode>,

    /// What the open bookmark adds to `[safety] protect`.
    ///
    /// Added to the global list rather than replacing it, and dropped when
    /// the connection closes -- the same lifetime as the archive override
    /// below, for the same reason: it is a fact about the connection in
    /// front of you, and a plan built after it closes is not that plan.
    bookmark_protect: Vec<String>,

    /// Where the open bookmark wants its archives, if it names a place.
    ///
    /// Held apart from `connection`, which exists to reopen a dropped
    /// session and is therefore set only for connections that *have* one. A
    /// `local` bookmark has no session and still gets to say where its
    /// archives go, so the two cannot be the same field. Cleared when the
    /// connection is closed, because the override's whole scope is "while
    /// this bookmark is open".
    bookmark_archive_dir: Option<PathBuf>,

    /// The bookmark the live connection was opened from.
    ///
    /// Kept so a dropped session can be re-established from the same
    /// details. Distinct from `connecting`, which is the *in-flight* attempt
    /// and is cleared the moment one succeeds or fails.
    connection: Option<Bookmark>,

    /// An editor the event loop should run, once it has given the terminal
    /// back. Taken by the loop, never left set across a frame.
    pub edit_request: Option<EditRequest>,

    /// Scratch directories holding remote files handed to a desktop
    /// handler, kept until lazysync exits.
    ///
    /// Not the same lifetime as an edit's scratch copy, and deliberately:
    /// an editor is waited for, so `finish_edit` knows the moment it is
    /// finished with the file and removes the directory then. A desktop
    /// handler is not waited for -- `xdg-open` returns having handed off --
    /// so nothing here ever learns that the viewer has closed. Exit is the
    /// latest moment that is still lazysync's to act on, and `Drop` is what
    /// makes it happen on a panic as well as a quit.
    retained_scratch: Vec<PathBuf>,

    /// When the keepalive last ran, or `None` if nothing has a session.
    ///
    /// The schedule is "this long after the last ping", not a fixed wall
    /// clock: a listing that just happened is itself proof the session is
    /// alive, so there is no reason to follow it with a stat a second later.
    keepalive_at: Option<Instant>,

    /// Where everything was on the last frame, so a click can be matched to
    /// what the user was pointing at. Written by `ui::draw`, read by the
    /// event loop, and rebuilt from nothing every frame.
    pub hits: HitMap,

    /// A plan being walked on a worker thread, if there is one.
    ///
    /// Planning lists every directory on both sides, which on a remote is a
    /// round trip each, and a server that goes quiet can hold one of those
    /// for as long as the socket's stall timeout allows. Doing that on the
    /// thread that draws is what made a slow plan indistinguishable from a
    /// hang -- so it is done on a worker, and this is what the loop pumps
    /// while it runs. See [`Planning`].
    planning: Option<Planning>,

    /// The chord in progress: the keys pressed that have not yet resolved.
    ///
    /// Mirrored here from `event::Dispatcher` after every press, because
    /// widgets draw from `App` and never from the dispatcher. Without it the
    /// first key of a chord produced no evidence on screen at all -- `s` is
    /// bound to nothing on its own, so pressing it looked exactly like a key
    /// that had not arrived.
    pub pending_keys: Vec<ModifiedKey>,

    /// Which bookmark a password prompt or host key dialog belongs to.
    connecting: Option<Bookmark>,
    /// A host key awaiting approval, kept so that accepting it can record the
    /// key rather than having to re-read it from the server.
    host_key: Option<Box<HostKey>>,
}

/// A tree walk out on a worker thread.
///
/// Both panes' backends go with it -- a plan compares two trees, so it needs
/// both -- and come home in the same message as the plan. Until then each
/// pane holds a [`browser::Parked`] stand-in and the main loop accepts
/// nothing but quitting and the stop key, for the same reason it does while
/// a listing is out: the backends are genuinely elsewhere.
pub struct Planning {
    /// The backends, in pane order, and what the walk produced.
    answer: mpsc::Receiver<([Box<dyn Vfs>; 2], Walked)>,
    /// Where the walk has got to, and the flag that stops it.
    counts: Arc<progress::Counts>,
    since: Instant,
    /// When the stop key was pressed, if it has been.
    ///
    /// **A stop has to finish in a bounded time**, and the walk cannot
    /// promise that: it checks the flag between listings, so a walk inside
    /// one that will not return never sees it at all. Reported as exactly
    /// that -- the key pressed, a hundred seconds waited, nothing. So the
    /// press is timed, and once the grace period is up lazysync stops waiting
    /// for the walk to agree. See [`App::GIVE_UP_AFTER`].
    stop_asked: Option<Instant>,
    /// What the status line calls it: `planning push`.
    label: String,
    /// What to do with the plan when it lands.
    next: Planned,
}

/// What a finished walk turns into.
///
/// Carried rather than recomputed, because by the time the plan lands the
/// panes may have been reloaded and the marks that scoped it are no longer
/// the fact they were when the key was pressed.
/// What a walk on the worker thread produced.
///
/// Two walks share the thread, the stop key, the grace period and the status
/// line that counts directories, because the thing that made them worth
/// moving off the drawing thread is the same: they list a whole tree, and a
/// remote listing can hold for as long as a socket's stall timeout. A sum
/// type rather than a second `Planning` struct -- duplicating that machinery
/// would mean two copies of the give-up logic, and the second one would be
/// the one nobody tested.
enum Walked {
    Planned(Box<Plan>),
    /// A copy that has been taken, or stopped part way.
    Archived(Box<archive::write::Outcome>),
}

/// What to do with a finished walk.
enum Planned {
    OneWay {
        mode: SyncMode,
        scoped_names: Vec<String>,
        /// Set when watch mode started this, with how many changes it saw.
        /// Watch applies without confirmation, and the log records that the
        /// plan was never reviewed.
        unattended: Option<usize>,
    },
    Bisync {
        local_root: PathBuf,
        remote_key: String,
        first_run: bool,
    },
    /// Finish the archive this walk was filling: flip `complete`, or clear
    /// the remains away if it was stopped.
    Archive { meta: Box<archive::Meta> },
}

impl App {
    /// Build an app with both panes on the local filesystem.
    ///
    /// Both panes start local even when the bookmark screen is in front: a
    /// connection replaces the right-hand pane when it opens, so the browser
    /// never has to cope with a pane that does not exist yet.
    pub fn new(config: Config, left: PathBuf, right: PathBuf) -> anyhow::Result<Self> {
        let palette = config.theme.palette()?;
        let keymaps = config.keymaps();

        let panes = [
            Pane::new(Box::new(LocalFs::new()), left, &config),
            Pane::new(Box::new(LocalFs::new()), right, &config),
        ];

        // A broken bookmarks file should not stop lazysync from starting: it
        // is still a usable local file manager, and refusing to launch would
        // leave no way to fix the file from here.
        let mut store = BookmarkStore::load_default().unwrap_or_else(|e| {
            tracing::warn!("ignoring unreadable bookmarks: {e}");
            BookmarkStore::default()
        });
        // After the load, and after the failure path above, so the connection
        // list is never empty even when the file is missing or unreadable.
        store.add_builtins();

        let mut app = Self {
            focus: config.default_pane.index(),
            sync_browse: config.sync_browse.enabled,
            union_view: config.sync_browse.union_view,
            union_cursor: 0,
            desynced: false,
            overlay: Overlay::None,
            status: String::new(),
            status_kind: StatusKind::Note,
            should_quit: false,
            screen: Screen::Browser,
            store,
            bookmark_cursor: 0,
            bookmark_filter: String::new(),
            form: None,
            plan: None,
            plan_cursor: 0,
            // The identical files start folded: a plan whose review list is
            // nine-tenths `=` rows is a plan nobody reads.
            folded: if config.confirm.fold_skipped {
                vec![Section::Skipped]
            } else {
                Vec::new()
            },
            plan_mode: SyncMode::Push,
            bisync_snapshot: None,
            watcher: None,
            local_watch: [None, None],
            transfer_engine: "native",
            audit_entries: Vec::new(),
            log_cursor: 0,
            archives: Vec::new(),
            archive_cursor: 0,
            transfer_confirmed: true,
            last_report: None,
            transfer: None,
            active_profile: None,
            default_sync: None,
            bookmark_protect: Vec::new(),
            bookmark_archive_dir: None,
            connection: None,
            edit_request: None,
            retained_scratch: Vec::new(),
            keepalive_at: None,
            hits: HitMap::default(),
            planning: None,
            pending_keys: Vec::new(),
            connecting: None,
            host_key: None,
            palette,
            keymaps,
            config,
            panes,
        };

        if app.sync_browse {
            sync_browse::anchor_both(&mut app.panes);
        }

        Ok(app)
    }

    /// Open on the bookmark list instead of the browser.
    pub fn start_on_bookmarks(&mut self) {
        self.screen = Screen::Bookmarks;
    }

    /// Which keymap applies to the next key press.
    ///
    /// Derived from what is on screen rather than stored, so the keymap in
    /// effect and what the user is looking at cannot disagree.
    pub const fn mode(&self) -> Mode {
        // An overlay is in front of whatever screen is behind it, so it wins.
        match &self.overlay {
            Overlay::Help { .. } => return Mode::Help,
            Overlay::Prompt(_) => return Mode::Prompt,
            // The dialog has its own keymap rather than the confirmation
            // window's. Sharing one meant a layout that moved `n` onto a
            // motion -- which is what Colemak does -- silently took the
            // answer "no" with it, leaving a dialog whose own footer named a
            // key that did nothing.
            Overlay::Question(_) => return Mode::Question,
            Overlay::None => {}
        }

        match self.screen {
            Screen::Bookmarks => Mode::Bookmarks,
            Screen::Browser => Mode::Browser,
            Screen::Form => Mode::Form,
            Screen::Confirm => Mode::Confirm,
            Screen::Transfer => Mode::Queue,
            Screen::Log => Mode::Log,
            Screen::Archives => Mode::Archives,
        }
    }

    pub fn focused(&self) -> &Pane {
        &self.panes[self.focus]
    }

    pub fn focused_mut(&mut self) -> &mut Pane {
        &mut self.panes[self.focus]
    }

    const fn other_index(&self) -> usize {
        1 - self.focus
    }

    /// Rows shown when union view is on.
    pub fn union_rows(&self) -> Vec<UnionRow> {
        union::merge(
            self.panes[0].entries(),
            self.panes[1].entries(),
            self.panes[self.focus].sort,
            self.panes[self.focus].dirs_first,
        )
    }

    /// How many rows the focused view has.
    fn row_count(&self) -> usize {
        if self.union_view {
            self.union_rows().len()
        } else {
            self.focused().len()
        }
    }

    // ── Dispatch ─────────────────────────────────────────────────────────

    /// Say that a blocking action has started, if this is one of them.
    ///
    /// Returns whether anything was announced, which is the event loop's cue
    /// to draw a frame *before* dispatching.
    ///
    /// The need is structural: planning a sync walks both trees inside a
    /// single call -- one round trip per directory over SFTP -- and the loop
    /// cannot draw while that runs. `begin_sync` has always set "planning
    /// push...", and nobody has ever seen it: the next frame is drawn after
    /// the work it describes has finished, which is exactly when it stops
    /// being news. Meanwhile the terminal sits there not redrawing and not
    /// answering keys, which reads as a crash rather than as work.
    ///
    /// This is a stopgap and should be read as one. The real fix is a planner
    /// that yields the way [`Self::step_transfer`] does, at which point there
    /// is a spinner, a running count, and an Esc that works. Until then, this
    /// is the difference between a slow program and a frozen one.
    pub fn announce_work(&mut self, action: Action) -> bool {
        let Some(message) = self.working_on(action) else {
            return false;
        };

        self.status = message;
        self.status_kind = StatusKind::Answer;
        true
    }

    /// What to say before `action` blocks, or `None` if it does not.
    fn working_on(&self, action: Action) -> Option<String> {
        match (self.mode(), action) {
            (
                Mode::Browser,
                Action::SyncPush
                | Action::SyncPull
                | Action::SyncMirror
                | Action::SyncProfile
                | Action::SyncBisync,
            ) => Some(format!("planning {}...", action.label())),

            // Both open the selected connection -- see `handle_bookmarks`.
            // Named, because "opening..." on a list of connections leaves the
            // one question worth answering unanswered.
            (Mode::Bookmarks, Action::OpenItem | Action::EnterDir) => {
                Some(format!("opening {}...", self.selected_bookmark()?.name))
            }

            // Two listings, which on a remote with a large directory is its
            // own noticeable pause.
            (Mode::Browser, Action::Refresh) => Some("reloading...".into()),

            _ => None,
        }
    }

    /// Apply an action in the current mode.
    pub fn handle(&mut self, action: Action) {
        // Every action starts from "ambient". A handler that wants its
        // message to stand out says so while setting it; one that does not
        // cannot inherit the last action's emphasis.
        self.status_kind = StatusKind::Note;

        // Hiding is about the window rather than about what is in it, so it
        // is answered here instead of nine times over. Bound in one mode or
        // in all of them, it means the same thing and does the same thing --
        // which is also why it is safe above the dispatch: no screen has a
        // competing reading of "put this away".
        if action == Action::Hide {
            self.hide_window();
            return;
        }

        match self.mode() {
            Mode::Bookmarks => self.handle_bookmarks(action),
            Mode::Browser => self.handle_browser(action),
            Mode::Form => self.handle_form(action),
            Mode::Help => self.handle_help(action),
            Mode::Prompt => self.handle_prompt(action),
            Mode::Confirm => self.handle_confirm(action),
            Mode::Question => self.handle_question(action),
            Mode::Queue => self.handle_queue(action),
            Mode::Log => self.handle_log(action),
            Mode::Archives => self.handle_archives(action),
        }
    }

    /// Ask whatever is hosting the popup to stop showing it.
    ///
    /// Nothing here closes or forgets anything, and that is the feature: a
    /// hidden lazysync is a running one, so the connection, the marks, the
    /// cursor and a transfer in flight are all where you left them when the
    /// pane comes back. Quitting is the other key.
    ///
    /// A failure is reported as a `Problem` and left on the status line
    /// rather than announced, because of *when* it will be read. If the
    /// command worked, nobody is looking at this screen; if it did not, the
    /// line is still there whenever the user next glances at a window that
    /// did not go away, and by then the keystroke is the only thing it can
    /// be explaining.
    fn hide_window(&mut self) {
        match zide::hide(&self.config.zide.hide_command) {
            Ok(()) => self.status.clear(),
            Err(why) => {
                self.status = why;
                self.status_kind = StatusKind::Problem;
            }
        }
    }

    /// A printable character typed in a text-input mode.
    pub fn handle_text(&mut self, ch: char) {
        // A prompt is in front of the form, so it gets the character first.
        if self.overlay_is_prompt() {
            self.edit_prompt(|input| input.insert(ch));
            self.prompt_text_changed();
            return;
        }

        if let Some(form) = &mut self.form {
            form.insert(ch);
        }
    }

    /// Backspace in a text-input mode.
    pub fn handle_backspace(&mut self) {
        if self.overlay_is_prompt() {
            self.edit_prompt(TextInput::backspace);
            self.prompt_text_changed();
            return;
        }

        if let Some(form) = &mut self.form {
            form.backspace();
        }
    }

    fn overlay_is_prompt(&self) -> bool {
        matches!(self.overlay, Overlay::Prompt(_))
    }

    /// Apply an edit to whatever the prompt is holding.
    ///
    /// Takes the operation rather than inlining five near-identical `if let`
    /// chains, and does *not* react to the result: moving the caret changes
    /// nothing a search needs to hear about, so the two are separate calls
    /// and only the edits that alter the text make the second one.
    fn edit_prompt(&mut self, edit: impl FnOnce(&mut TextInput)) {
        if let Overlay::Prompt(prompt) = &mut self.overlay {
            edit(&mut prompt.input);
        }
    }

    /// React to the prompt's text having changed.
    ///
    /// Search and filtering are incremental: every edit moves the cursor, so
    /// you can see what you are typing towards. A password obviously is not.
    ///
    /// One function for every kind of edit, because the reaction must not
    /// depend on which key caused it -- deleting forward changes the query
    /// exactly as much as backspacing does, and only one of those used to be
    /// wired up.
    fn prompt_text_changed(&mut self) {
        let Overlay::Prompt(prompt) = &self.overlay else {
            return;
        };

        // The text is read inside the arms that need it, so a password is
        // never copied out of the prompt on its way through here.
        match prompt.kind.clone() {
            PromptKind::Search => {
                let query = prompt.input.as_str().to_owned();
                // An empty query is the box being cleared, not a search for
                // nothing: jumping the cursor on it would be a result for a
                // string nobody typed.
                if !query.is_empty() {
                    self.search(&query, true, false);
                }
            }
            PromptKind::FilterBookmarks => {
                self.bookmark_filter = prompt.input.as_str().to_owned();
                self.clamp_bookmark_cursor();
            }
            // A name, a mode and a password are all typed in full before
            // they mean anything.
            PromptKind::Password { .. }
            | PromptKind::NewFile
            | PromptKind::NewDir
            | PromptKind::Rename { .. }
            | PromptKind::Chmod { .. }
            | PromptKind::ArchiveNote { .. }
            | PromptKind::EditArchiveNote { .. } => {}
        }
    }

    // ── Mouse ────────────────────────────────────────────────────────────

    /// A click on something the last frame drew.
    ///
    /// One click selects; a second one on the same thing acts. The split is
    /// what every file manager does, and here it earns its keep twice over:
    /// the confirmation window is a screen where a stray click that acted
    /// could exclude a row from a sync without anybody noticing, and the
    /// browser is one where it could walk into a remote directory and spend
    /// a listing on it.
    ///
    /// The selection is applied here; the *action* a double click asks for is
    /// returned rather than run, so that it goes through the event loop's
    /// dispatch like a keypress does. That is not ceremony: opening a
    /// connection blocks for seconds, and the loop is where the frame saying
    /// so gets drawn.
    ///
    /// What is returned is deliberately an *existing* action rather than new
    /// behaviour, so the mouse can never do something the keyboard cannot.
    #[must_use = "a double click asks for an action; dropping it makes it a single click"]
    pub fn handle_click(&mut self, target: Target, double: bool) -> Option<Action> {
        self.status_kind = StatusKind::Note;

        match target {
            // The help overlay has nothing to select, and a shield exists
            // precisely so that the click stops here.
            Target::Blocked | Target::Help => None,

            Target::Pane { pane, row } => {
                if self.screen != Screen::Browser {
                    return None;
                }

                // Clicking into a pane focuses it, which is the half of this
                // that matters most: it is `tab` without aiming for the key.
                if self.focus != pane {
                    self.focus = pane;
                    self.status.clear();
                }

                let row = row?;

                if self.union_view {
                    self.union_cursor = row.min(self.row_count().saturating_sub(1));
                } else {
                    self.panes[pane].set_cursor(row);
                    // Focus moved to this pane just above, so clicking the
                    // other side makes it the leader and the mirror follows
                    // the click -- which is what the keyboard does too.
                    self.after_cursor_moved(pane);
                }

                double.then_some(Action::EnterDir)
            }

            Target::Bookmark(index) => {
                self.bookmark_cursor = index;
                self.clamp_bookmark_cursor();
                double.then_some(Action::OpenItem)
            }

            Target::Field(index) => {
                let form = self.form.as_mut()?;
                let field = form.fields.get(index)?;
                // A dimmed field is not reachable by keyboard either -- the
                // auth method it belongs to is not the one selected -- so a
                // click must not be the one way to land on it.
                if !form.is_relevant(field.id) {
                    return None;
                }
                form.cursor = index;

                // Cycling a choice is what "opening" a form row means. On a
                // text field this is a no-op, which is right: double-clicking
                // a name should not rewrite it.
                double.then_some(Action::NextChoice)
            }

            Target::PlanEntry(index) => {
                self.plan_cursor = index;
                // `ToggleRow` already means "fold" on a heading and "include
                // or exclude" on a row, so the mouse inherits both without a
                // second rule about which is which.
                double.then_some(Action::ToggleRow)
            }

            Target::LogEntry(index) => {
                self.log_cursor = index.min(self.audit_entries.len().saturating_sub(1));
                None
            }

            Target::ArchiveEntry(index) => {
                self.archive_cursor = index.min(self.archives.len().saturating_sub(1));
                // The keyboard's own action, which opens a plan and moves
                // nothing -- so the worst a double click can do here is show
                // somebody a confirmation window. The restore that deletes is
                // on a key the mouse has no way to reach, which is the right
                // way round.
                double.then_some(Action::RestoreArchive)
            }

            Target::Answer(answer) => {
                let Overlay::Question(question) = &mut self.overlay else {
                    return None;
                };
                question.answer = answer;
                // Two clicks to confirm, same as everywhere else. On this
                // dialog in particular -- it only ever guards something that
                // cannot be taken back -- that is a feature.
                double.then_some(Action::Submit)
            }
        }
    }

    /// The wheel, over whatever is under the pointer.
    ///
    /// It never changes focus: looking at the other pane should not take you
    /// out of the one you are working in, and a wheel is easy to nudge.
    pub fn handle_scroll(&mut self, target: Target, down: bool) {
        /// Lines per notch. Three is the usual compromise: one feels broken,
        /// a page loses your place.
        const LINES: isize = 3;

        let delta = if down { LINES } else { -LINES };

        match target {
            Target::Blocked | Target::Answer(_) => {}

            Target::Pane { pane, .. } => {
                if self.union_view {
                    // One shared cursor, so which pane it was over makes no
                    // difference.
                    self.move_cursor(delta);
                } else {
                    self.panes[pane].move_cursor(delta);
                    // Only mirrors if the wheel was over the leader; see
                    // `after_cursor_moved`. Scrolling the other pane with the
                    // pointer is a look, not a move.
                    self.after_cursor_moved(pane);
                }
            }

            Target::Bookmark(_) => self.move_bookmark_cursor(delta),

            Target::Field(_) => {
                if let Some(form) = &mut self.form {
                    form.move_cursor(delta);
                }
            }

            Target::PlanEntry(_) => {
                let Some(plan) = &self.plan else { return };
                let last = confirm::entries(plan, &self.folded).len().saturating_sub(1);
                self.plan_cursor = self.plan_cursor.saturating_add_signed(delta).min(last);
            }

            Target::LogEntry(_) => {
                let last = self.audit_entries.len().saturating_sub(1);
                self.log_cursor = self.log_cursor.saturating_add_signed(delta).min(last);
            }

            Target::ArchiveEntry(_) => {
                let last = self.archives.len().saturating_sub(1);
                self.archive_cursor = self.archive_cursor.saturating_add_signed(delta).min(last);
            }

            Target::Help => {
                if let Overlay::Help { scroll } = &mut self.overlay {
                    // No upper clamp here: only the renderer knows how long
                    // the help turned out to be, and it clamps there.
                    *scroll = scroll.saturating_add_signed(delta);
                }
            }
        }
    }

    // ── Bookmarks screen ─────────────────────────────────────────────────

    /// The bookmarks matching the current filter, with their store indices.
    pub fn visible_bookmarks(&self) -> Vec<(usize, &Bookmark)> {
        let needle = self.bookmark_filter.to_lowercase();
        self.store
            .bookmarks
            .iter()
            .enumerate()
            .filter(|(_, b)| {
                needle.is_empty()
                    || b.name.to_lowercase().contains(&needle)
                    || b.host.to_lowercase().contains(&needle)
            })
            .collect()
    }

    pub fn selected_bookmark(&self) -> Option<&Bookmark> {
        self.visible_bookmarks()
            .get(self.bookmark_cursor)
            .map(|(_, b)| *b)
    }

    fn clamp_bookmark_cursor(&mut self) {
        let count = self.visible_bookmarks().len();
        self.bookmark_cursor = self.bookmark_cursor.min(count.saturating_sub(1));
    }

    fn handle_bookmarks(&mut self, action: Action) {
        match action {
            Action::MoveDown => self.move_bookmark_cursor(1),
            Action::MoveUp => self.move_bookmark_cursor(-1),
            Action::HalfPageDown | Action::PageDown => self.move_bookmark_cursor(10),
            Action::HalfPageUp | Action::PageUp => self.move_bookmark_cursor(-10),
            Action::MoveTop => self.bookmark_cursor = 0,
            Action::MoveBottom => {
                self.bookmark_cursor = self.visible_bookmarks().len().saturating_sub(1);
            }

            Action::OpenItem | Action::EnterDir => self.open_selected_bookmark(),

            Action::NewItem => {
                self.form = Some(ConnectionForm::new(self.config.connection.allow_insecure));
                self.screen = Screen::Form;
                self.status = "new connection".into();
            }
            // The built-in entry has nothing to edit and cannot be removed.
            // Both say so rather than opening a form over fields that mean
            // nothing, or asking a question whose yes would do nothing.
            Action::EditItem => match self.selected_bookmark() {
                Some(bookmark) if bookmark.builtin => {
                    self.status = format!("{} is built in -- nothing to configure", bookmark.name);
                    self.status_kind = StatusKind::Problem;
                }
                Some(bookmark) => {
                    self.form = Some(ConnectionForm::edit(
                        bookmark,
                        self.config.connection.allow_insecure,
                    ));
                    self.screen = Screen::Form;
                    self.status.clear();
                }
                None => self.status = "nothing to edit".into(),
            },
            Action::DeleteItem => match self.selected_bookmark() {
                Some(bookmark) if bookmark.builtin => {
                    self.status = format!("{} is built in and cannot be deleted", bookmark.name);
                    self.status_kind = StatusKind::Problem;
                }
                Some(bookmark) => {
                    let name = bookmark.name.clone();
                    self.overlay = Overlay::Question(Question::new(
                        format!("Delete the connection {name:?}?"),
                        Pending::DeleteBookmark { name },
                        Pending::Nothing,
                    ));
                }
                None => self.status = "nothing to delete".into(),
            },

            Action::Search => {
                self.overlay = Overlay::Prompt(Prompt {
                    kind: PromptKind::FilterBookmarks,
                    input: TextInput::new(self.bookmark_filter.clone()),
                });
            }

            Action::Refresh => match BookmarkStore::load_default() {
                Ok(store) => {
                    self.store = store;
                    self.clamp_bookmark_cursor();
                    self.status = "reloaded bookmarks".into();
                }
                Err(e) => self.status = format!("could not reload: {e}"),
            },

            Action::Help => self.overlay = Overlay::Help { scroll: 0 },
            Action::Cancel => {
                // Clears the filter, and otherwise does nothing: this is the
                // first screen, so there is nothing behind it.
                //
                // It used to drop to the two-pane browser, which is how you
                // reached a local-to-local sync. That is now the "Local
                // transfer" entry in this very list -- a row you can read
                // before you open it, rather than a screen you arrive at by
                // pressing Escape and have to deduce.
                if self.bookmark_filter.is_empty() {
                    self.status.clear();
                } else {
                    self.bookmark_filter.clear();
                    self.clamp_bookmark_cursor();
                }
            }
            Action::Quit => self.should_quit = true,

            _ => {}
        }
    }

    fn move_bookmark_cursor(&mut self, delta: isize) {
        let count = self.visible_bookmarks().len();
        if count == 0 {
            self.bookmark_cursor = 0;
            return;
        }
        self.bookmark_cursor = self
            .bookmark_cursor
            .saturating_add_signed(delta)
            .min(count - 1);
    }

    /// Start opening the selected bookmark.
    fn open_selected_bookmark(&mut self) {
        let Some(bookmark) = self.selected_bookmark().cloned() else {
            self.status = "no connections yet -- press n to add one".into();
            return;
        };
        self.begin_open(&bookmark);
    }

    /// Step one of opening a connection: establish who the server is.
    ///
    /// The host key is checked *before* any secret is collected. Doing it the
    /// other way round would mean typing a password at a server whose identity
    /// has not been established -- and would also mean holding that password
    /// across a dialog, which is exactly what should not happen.
    pub fn begin_open(&mut self, bookmark: &Bookmark) {
        let target = bookmark.target();

        // Local needs no handshake, no credential and no connection. It is
        // handled first so none of the machinery below has to carry a
        // "unless it is local" clause.
        if matches!(target.protocol, crate::connection::Protocol::Local) {
            self.open_local_transfer(bookmark);
            return;
        }

        if !target.protocol.is_implemented() {
            self.status = format!(
                "{} is not supported yet: {}",
                target.protocol,
                target
                    .protocol
                    .unavailable_because()
                    .unwrap_or("see docs/PLAN.md")
            );
            return;
        }

        // Before the password prompt, not after it. `finish_open` refuses
        // this too -- it is the funnel every path reaches -- but a refusal
        // that arrives only once you have typed a password into a dialog has
        // already taken the credential somewhere it did not need to go.
        if let Some(refusal) = self.insecure_refusal(target.protocol) {
            self.status = refusal;
            self.status_kind = StatusKind::Problem;
            return;
        }

        // Only the SSH family has a host key to check. For the others there is
        // nothing to establish before collecting a credential -- which is
        // itself worth knowing: an FTP password goes to whatever answered on
        // port 21, and FTPS is the only version of that with a server identity
        // to verify at all.
        if !target.protocol.is_ssh() {
            self.collect_secret_and_open(bookmark);
            return;
        }

        self.status = format!("checking the host key for {}...", bookmark.name);

        match ssh::precheck(&target) {
            Ok(ssh::Precheck::Trusted) => self.collect_secret_and_open(bookmark),
            Ok(ssh::Precheck::Unknown {
                fingerprint,
                host_port,
                key,
            }) => {
                self.connecting = Some(bookmark.clone());
                self.host_key = Some(key);
                self.overlay = Overlay::Question(Question::new(
                    format!(
                        "{host_port} is not in known_hosts. Fingerprint {fingerprint}. \
                         Check it against the server before trusting it. Trust and continue?"
                    ),
                    Pending::TrustHostKey,
                    Pending::Nothing,
                ));
            }
            Ok(ssh::Precheck::Changed {
                fingerprint,
                host_port,
                known_hosts,
            }) => {
                // Deliberately *not* a yes/no question. A changed host key is
                // either a rebuilt server or someone in the middle, and
                // offering the same casual prompt as a first connection is how
                // people get trained to click through it. Clearing it means
                // editing known_hosts by hand, on purpose.
                self.connecting = None;
                self.host_key = None;
                self.status = format!(
                    "REFUSED: the host key for {host_port} changed (now {fingerprint}). If you \
                     expected this, remove its line from {}",
                    known_hosts.display()
                );
            }
            Err(e) => {
                self.connecting = None;
                self.host_key = None;
                self.status = format!("could not reach it: {e}");
            }
        }
    }

    /// Step two: get the secret, if one is needed at all.
    fn collect_secret_and_open(&mut self, bookmark: &Bookmark) {
        // A protocol with no credential of its own is opened straight away.
        // rclone keeps its own secrets, so prompting would ask for something
        // lazysync has nowhere to put.
        if !bookmark.protocol.needs_credentials() {
            self.finish_open(bookmark, None);
            return;
        }

        // The keyring first, then the prompt. Agent and key auth reach
        // neither, which is why opening a bookmark usually shows nothing but
        // its name.
        let stored = bookmark
            .remember_password
            .then(|| secrets::get(&bookmark.name))
            .flatten();

        if must_ask_for_password(bookmark.auth, stored.is_some()) {
            self.connecting = Some(bookmark.clone());
            self.overlay = Overlay::Prompt(Prompt {
                kind: PromptKind::Password {
                    bookmark: bookmark.name.clone(),
                },
                input: TextInput::default(),
            });
            return;
        }

        self.finish_open(bookmark, stored.as_ref());
    }

    /// Step three: open the session.
    ///
    /// Public because opening a named bookmark with a credential already in
    /// hand is a real entry point -- `lazysync open <name>` and the zide
    /// auto-open both arrive here -- and because a reconnect test needs to
    /// establish a session the same way the UI does rather than a way that
    /// only tests use.
    pub fn finish_open(&mut self, bookmark: &Bookmark, secret: Option<&Secret>) {
        let target = bookmark.target();

        // Refused here rather than only hidden from the protocol field, which
        // is the difference between a setting and a decoration: a bookmark
        // can arrive from a file somebody wrote by hand, from an import, or
        // from a version of lazysync that predates the setting, and every one
        // of those reaches this function.
        if let Some(refusal) = self.insecure_refusal(target.protocol) {
            self.status = refusal;
            self.status_kind = StatusKind::Problem;
            return;
        }

        self.status = format!("connecting to {}...", bookmark.name);

        // Boxed as `dyn Vfs` because rclone's backend is a different type
        // from the `remotefs` adapter, and `open_connection` only ever needed
        // the trait.
        let opened: Result<Box<dyn Vfs>, _> = if target.protocol.is_ssh() {
            ssh::open(&target, secret).map(|fs| Box::new(fs) as Box<dyn Vfs>)
        } else if matches!(target.protocol, Protocol::Rclone) {
            // The host field carries the remote's name: `rclone://gdrive/x`
            // is the remote `gdrive`. There is no session to establish, so
            // this cannot fail for network reasons -- only for a remote that
            // is not in rclone.conf.
            rclone::RcloneFs::open(&target.host).map(|fs| Box::new(fs) as Box<dyn Vfs>)
        } else {
            ftp::open(&target, secret, self.config.connection.timeout())
                .map(|fs| Box::new(fs) as Box<dyn Vfs>)
        };

        match opened {
            Ok(fs) => self.open_connection(bookmark, fs, secret),
            Err(e) => {
                self.connecting = None;
                self.host_key = None;
                self.status = format!("could not connect: {e}");

                // A refused password that came out of the keyring is a dead
                // end otherwise: nothing in the UI reaches that entry, so
                // every retry sends the same wrong secret and gets the same
                // answer. Asking first rather than clearing it on the spot --
                // a server that is misconfigured for an afternoon, or an
                // account locked for too many attempts, also answers "no",
                // and throwing away a password that was right would turn a
                // temporary failure into a lost credential.
                if offer_to_forget(&e, secrets::get(&bookmark.name).is_some()) {
                    self.overlay = Overlay::Question(Question::new(
                        format!(
                            "The saved password for {} was refused. Forget it and be asked for a \
                             new one?",
                            bookmark.name
                        ),
                        Pending::ForgetPassword {
                            name: bookmark.name.clone(),
                        },
                        Pending::Nothing,
                    ));
                }
            }
        }
    }

    /// Put a live connection in the right-hand pane and show the browser.
    fn open_connection(
        &mut self,
        bookmark: &Bookmark,
        mut fs: Box<dyn Vfs>,
        secret: Option<&Secret>,
    ) {
        // Where to start: the bookmark's remote path, then the remote home,
        // then the root. Opening `/` on a server where you only have a home
        // directory is technically correct and practically useless.
        let start = bookmark
            .remote_path
            .clone()
            .or_else(|| fs.home())
            .unwrap_or_else(|| PathBuf::from("/"));

        if let Some(local) = &bookmark.local_path {
            self.panes[0] = Pane::new(Box::new(LocalFs::new()), local.clone(), &self.config);
        }
        self.panes[1] = Pane::new(fs, start, &self.config);

        // Save the password only once the connection has actually worked --
        // storing a credential that turns out to be wrong is worse than not
        // storing one.
        if bookmark.remember_password {
            if let Some(secret) = secret.filter(|s| !s.is_empty()) {
                if let Err(e) = secrets::set(&bookmark.name, secret) {
                    self.status = e.to_string();
                }
            }
        }

        self.active_profile = bookmark.sync_profile.clone();
        self.bookmark_protect = bookmark.protect.clone().unwrap_or_default();
        self.bookmark_archive_dir = bookmark.archive_dir.clone();
        self.default_sync = bookmark.default_sync;
        self.sync_browse = bookmark.sync_browse || self.config.sync_browse.enabled;
        if self.sync_browse {
            sync_browse::anchor_both(&mut self.panes);
        }
        self.desynced = false;
        self.focus = self.config.default_pane.index();

        self.connecting = None;
        self.host_key = None;
        // Kept for the keepalive and for reconnecting: the pane holds a live
        // session, and when that dies this is the only record of what it was
        // a session *to*.
        self.connection = Some(bookmark.clone());
        self.keepalive_at = Some(Instant::now());
        self.screen = Screen::Browser;
        if self.status.starts_with("connecting") {
            self.status = format!("connected to {}", bookmark.name);
        }
    }

    /// Where the open connection points, or `None` when both panes are local.
    ///
    /// Taken from the pane rather than from a remembered bookmark name,
    /// because the pane is what is actually open: a bookmark opened and then
    /// navigated elsewhere, or a connection opened from a URL, both have a
    /// live endpoint and no name worth quoting back.
    fn open_connection_label(&self) -> Option<String> {
        self.panes
            .iter()
            .find(|pane| pane.vfs.scheme() != "local")
            .map(|pane| pane.vfs.display_path(pane.path()))
    }

    /// Drop any open connection and go back to the connection list.
    ///
    /// The remote pane is genuinely replaced rather than just hidden behind
    /// another screen. "Close the connection" has to be true when it is what
    /// the user was asked -- and leaving a live session attached to a screen
    /// nothing can navigate back to is a socket held open for no reason.
    fn close_connection(&mut self) {
        let home = dirs::home_dir().unwrap_or_else(|| PathBuf::from("."));
        for index in 0..self.panes.len() {
            if self.panes[index].vfs.scheme() != "local" {
                self.panes[index] = Pane::new(Box::new(LocalFs::new()), home.clone(), &self.config);
            }
        }

        // Synchronized browsing paired two specific roots; one of them no
        // longer exists. Leaving it on would couple a surviving pane to a
        // freshly-made one at home, which is a pairing nobody asked for.
        self.sync_browse = false;
        self.desynced = false;
        self.active_profile = None;
        self.bookmark_protect.clear();
        self.bookmark_archive_dir = None;
        self.default_sync = None;
        // Closing is a decision, so there is nothing left to keep alive and
        // nothing to reconnect to. Without this, the keepalive would go on
        // pinging a pane that is now the local filesystem.
        self.connection = None;
        self.keepalive_at = None;

        self.screen = Screen::Bookmarks;
        self.status.clear();
    }

    /// Open a local pair: two panes, both on this machine.
    ///
    /// Two kinds of entry arrive here. The built-in `Local transfer` row
    /// names neither side, so both panes start at `$HOME` and the screen is
    /// somewhere to *choose* from. A saved `local` bookmark names one or both
    /// -- `~/site/sandbox` against `~/site/www` -- and is already pointed at
    /// what it syncs. The difference is in the paths, so the only thing it
    /// changes below is what the status line can honestly say.
    ///
    /// Shares nothing with `finish_open` deliberately. That function's job is
    /// the aftermath of a *connection* -- storing a password that worked,
    /// clearing the host key, turning a "connecting..." status into a
    /// "connected" one -- and none of it applies. Threading a `None` through
    /// all of it would leave five conditionals to say "except when there is
    /// no server", which is how the local case ends up quietly wrong.
    fn open_local_transfer(&mut self, bookmark: &Bookmark) {
        let home = dirs::home_dir().unwrap_or_else(|| PathBuf::from("."));
        let left = bookmark.local_path.clone().unwrap_or_else(|| home.clone());
        let right = bookmark.remote_path.clone().unwrap_or(home);
        // Whether the entry says what it syncs, or only that it is local.
        let both_sides_named = bookmark.local_path.is_some() && bookmark.remote_path.is_some();

        self.panes[0] = Pane::new(Box::new(LocalFs::new()), left, &self.config);
        self.panes[1] = Pane::new(Box::new(LocalFs::new()), right, &self.config);

        self.active_profile = bookmark.sync_profile.clone();
        self.bookmark_protect = bookmark.protect.clone().unwrap_or_default();
        self.bookmark_archive_dir = bookmark.archive_dir.clone();
        self.default_sync = bookmark.default_sync;
        // `config.sync_browse.enabled` applies only to a bookmark that named
        // both roots, where this is a pairing of two trees like any other.
        // Where it did not -- the built-in entry, both panes at `$HOME` --
        // the two sides are already in step, so coupling them means every
        // move happens twice and the second pane becomes a mirror you cannot
        // steer, which is the opposite of what a two-pane browser is for.
        // Turn it on with the key once the panes are where you want them.
        self.sync_browse =
            bookmark.sync_browse || (both_sides_named && self.config.sync_browse.enabled);
        if self.sync_browse {
            sync_browse::anchor_both(&mut self.panes);
        }
        self.desynced = false;
        self.focus = self.config.default_pane.index();

        self.connecting = None;
        self.host_key = None;
        self.screen = Screen::Browser;
        // An entry that named its two directories has opened them; telling
        // its owner to pick a directory on each side would be instructions
        // for a screen they are not looking at.
        self.status = if both_sides_named {
            format!("opened {} -- both panes are local", bookmark.name)
        } else {
            "both panes are local -- pick a directory on each side".into()
        };
    }

    // ── Connection form ──────────────────────────────────────────────────

    fn handle_form(&mut self, action: Action) {
        let Some(form) = &mut self.form else {
            self.screen = Screen::Bookmarks;
            return;
        };

        match action {
            Action::MoveDown => form.move_cursor(1),
            Action::MoveUp => form.move_cursor(-1),
            // The caret on a text field, the value on a choice. See
            // `ConnectionForm::horizontal`.
            Action::NextChoice => form.horizontal(true),
            Action::PrevChoice => form.horizontal(false),
            Action::LineStart => form.caret_to_edge(false),
            Action::LineEnd => form.caret_to_edge(true),
            Action::DeleteForward => form.delete(),

            Action::Submit | Action::Apply => self.save_form(),

            Action::Cancel => {
                self.form = None;
                self.screen = Screen::Bookmarks;
                self.status = "discarded".into();
            }
            Action::Quit => self.should_quit = true,
            _ => {}
        }
    }

    fn save_form(&mut self) {
        let Some(form) = &mut self.form else { return };

        let bookmark = match form.to_bookmark() {
            Ok(bookmark) => bookmark,
            Err(message) => {
                form.error = Some(message.clone());
                self.status = message;
                return;
            }
        };

        // A rename replaces the old entry rather than leaving a duplicate
        // behind -- and takes its stored password with it, so the secret does
        // not outlive the name it was filed under.
        let renamed_from = form.editing.clone().filter(|old| *old != bookmark.name);

        if let Some(old) = &renamed_from {
            self.store.remove(old);
            if let Err(e) = secrets::forget(old) {
                tracing::debug!("could not forget the password for {old}: {e}");
            }
        }

        // Switching away from password auth should not leave a secret behind.
        if !bookmark.remember_password {
            if let Err(e) = secrets::forget(&bookmark.name) {
                tracing::debug!("could not forget the password for {}: {e}", bookmark.name);
            }
        }

        let name = bookmark.name.clone();
        self.store.upsert(bookmark);

        match self.store.save_default() {
            Ok(()) => {
                self.status = format!("saved {name}");
                self.form = None;
                self.screen = Screen::Bookmarks;
                // Put the cursor on what was just saved, so editing again is
                // one keystroke away.
                if let Some(index) = self
                    .visible_bookmarks()
                    .iter()
                    .position(|(_, b)| b.name == name)
                {
                    self.bookmark_cursor = index;
                }
            }
            Err(e) => {
                let message = format!("could not save: {e}");
                if let Some(form) = &mut self.form {
                    form.error = Some(message.clone());
                }
                self.status = message;
            }
        }
    }

    fn handle_browser(&mut self, action: Action) {
        let half_page = 10_isize;
        let page = 20_isize;

        match action {
            // ── Motion ───────────────────────────────────────────────────
            Action::MoveDown => self.move_cursor(1),
            Action::MoveUp => self.move_cursor(-1),
            Action::HalfPageDown => self.move_cursor(half_page),
            Action::HalfPageUp => self.move_cursor(-half_page),
            Action::PageDown => self.move_cursor(page),
            Action::PageUp => self.move_cursor(-page),
            Action::MoveTop => self.cursor_to(0),
            Action::MoveBottom => self.cursor_to(self.row_count().saturating_sub(1)),

            // ── Navigation ───────────────────────────────────────────────
            Action::EnterDir => self.enter(),
            Action::ParentDir => self.go_parent(),
            Action::GoHome => {
                if let Some(home) = self.focused_mut().vfs.home() {
                    self.navigate(home);
                } else {
                    self.status = "no home directory for this backend".into();
                }
            }
            Action::GoRoot => {
                let root = self.focused().vfs.root();
                self.navigate(root);
            }
            Action::Refresh => {
                for pane in &mut self.panes {
                    pane.request_reload();
                }
                self.status = "reloaded".into();
            }

            // ── Panes ────────────────────────────────────────────────────
            Action::NextPane | Action::PrevPane => {
                self.focus = self.other_index();
                self.status.clear();
            }
            Action::SyncOtherPaneHere => self.align_other_pane_once(),

            // ── View ─────────────────────────────────────────────────────
            Action::ToggleHidden => {
                // Both panes, not just the focused one: a comparison between
                // two listings filtered differently is misleading.
                for pane in &mut self.panes {
                    pane.toggle_hidden();
                }
                let shown = self.panes[0].show_hidden;
                self.status = format!("dotfiles {}", if shown { "shown" } else { "hidden" });
            }
            Action::ToggleSyncBrowse => self.toggle_sync_browse(),
            Action::ToggleUnionView => self.toggle_union_view(),
            Action::SyncPush => self.begin_sync(SyncMode::Push),
            Action::SyncPull => self.begin_sync(SyncMode::Pull),
            Action::SyncMirror => self.begin_sync(SyncMode::MirrorPush),
            Action::SyncProfile => self.begin_profile_sync(),
            Action::SyncBisync => self.begin_sync(SyncMode::Bisync),
            Action::ToggleWatch => self.toggle_watch(),
            Action::ShowLog => self.open_log(),
            Action::TakeArchive => self.take_archive(),
            Action::ShowArchives => self.open_archives(),
            Action::OpenExternal => self.open_external(),

            Action::NewFile => self.ask_name(PromptKind::NewFile, String::new()),
            Action::NewDir => self.ask_name(PromptKind::NewDir, String::new()),
            Action::Rename => self.begin_rename(),
            Action::Chmod => self.begin_chmod(),
            Action::DeleteFile => self.begin_delete(),
            Action::EditFile => self.begin_edit(),

            // Leaving the browser with a connection open ends that session:
            // the connection list cannot navigate back to a live browser, so
            // the only route back is to open a bookmark again, which
            // reconnects. Asking first is the difference between a keystroke
            // that changes screens and one that drops a session -- and `c`
            // sits next to nothing destructive, so it is easy to hit.
            Action::ShowConnections => match self.open_connection_label() {
                Some(where_to) => {
                    self.overlay = Overlay::Question(Question::new(
                        format!("Close the connection to {where_to}?"),
                        Pending::LeaveConnection,
                        Pending::Nothing,
                    ));
                }
                // Two local panes: nothing to close, so nothing to ask.
                None => self.close_connection(),
            },

            Action::ToggleDirSizes => {
                // Needs a recursive walk per directory, which over a network
                // backend is slow enough that it belongs with the transfer
                // queue rather than on the render path.
                self.status = "recursive directory sizes are not implemented yet".into();
            }
            Action::CycleSort => {
                for pane in &mut self.panes {
                    pane.cycle_sort();
                }
                self.status = format!("sorted by {}", self.focused().sort_key());
            }
            Action::ReverseSort => {
                for pane in &mut self.panes {
                    pane.reverse_sort();
                }
                let reversed = self.panes[0].sort.reverse;
                self.status = format!(
                    "sort order {}",
                    if reversed { "descending" } else { "ascending" }
                );
            }

            // ── Marks ────────────────────────────────────────────────────
            Action::ToggleMark => {
                if self.union_view {
                    self.status = "marks follow a single pane; leave union view first".into();
                } else {
                    self.focused_mut().toggle_mark();
                }
            }
            Action::MarkAll => self.focused_mut().mark_all(),
            Action::ClearMarks => self.focused_mut().clear_marks(),
            Action::InvertMarks => self.focused_mut().invert_marks(),

            // ── Search ───────────────────────────────────────────────────
            Action::Search => {
                self.overlay = Overlay::Prompt(Prompt {
                    kind: PromptKind::Search,
                    input: TextInput::default(),
                });
            }
            Action::SearchNext => self.repeat_search(true),
            Action::SearchPrev => self.repeat_search(false),

            // ── General ──────────────────────────────────────────────────
            Action::Help => self.overlay = Overlay::Help { scroll: 0 },
            Action::Cancel => {
                self.focused_mut().clear_marks();
                self.status.clear();
            }
            Action::Quit => self.should_quit = true,

            // Bound only in modes phase 1 does not display.
            _ => {}
        }
    }

    fn handle_help(&mut self, action: Action) {
        let Overlay::Help { scroll } = &mut self.overlay else {
            return;
        };

        match action {
            Action::MoveDown => *scroll += 1,
            Action::MoveUp => *scroll = scroll.saturating_sub(1),
            Action::HalfPageDown | Action::PageDown => *scroll += 10,
            Action::HalfPageUp | Action::PageUp => *scroll = scroll.saturating_sub(10),
            Action::MoveTop => *scroll = 0,
            // The help text's length is a render-time fact, so "to the bottom"
            // is clamped by the renderer rather than guessed at here.
            Action::MoveBottom => *scroll = usize::MAX,
            Action::Cancel => self.overlay = Overlay::None,
            Action::Quit => self.should_quit = true,
            _ => {}
        }
    }

    fn handle_prompt(&mut self, action: Action) {
        let Overlay::Prompt(prompt) = &self.overlay else {
            return;
        };
        let kind = prompt.kind.clone();

        match action {
            // The caret, on the same keys as the connection form and for the
            // same reason: every printable key in a prompt is literal text,
            // so the arrows are the only ones there are to spend.
            Action::PrevChoice => self.edit_prompt(TextInput::left),
            Action::NextChoice => self.edit_prompt(TextInput::right),
            Action::LineStart => self.edit_prompt(TextInput::start),
            Action::LineEnd => self.edit_prompt(TextInput::end),
            Action::DeleteForward => {
                self.edit_prompt(TextInput::delete);
                // Unlike the four above, this one changed the text, and an
                // incremental search has to follow it.
                self.prompt_text_changed();
            }

            Action::Submit => {
                // Moved out rather than cloned: a password that was copied
                // here would outlive the keystroke in a second allocation
                // nothing zeroes.
                let Overlay::Prompt(prompt) = std::mem::replace(&mut self.overlay, Overlay::None)
                else {
                    return;
                };
                let input = prompt.input.into_string();

                match kind {
                    PromptKind::Search => {
                        // Remember the query so `n`/`N` have something to
                        // repeat.
                        self.focused_mut().search = Some(input);
                    }
                    PromptKind::FilterBookmarks => {
                        self.bookmark_filter = input;
                        self.clamp_bookmark_cursor();
                    }
                    PromptKind::Password { .. } => {
                        let Some(bookmark) = self.connecting.clone() else {
                            self.status = "nothing was waiting for a password".into();
                            return;
                        };
                        // The secret lives exactly as long as this call: it is
                        // moved into `finish_open`, used, and dropped (zeroing
                        // itself) before the next frame is drawn.
                        let secret = Secret::new(input);
                        self.finish_open(&bookmark, Some(&secret));
                    }
                    PromptKind::NewFile => self.create_file(input.trim()),
                    PromptKind::NewDir => self.create_directory(input.trim()),
                    PromptKind::Rename { from } => self.rename_entry(&from, input.trim()),
                    PromptKind::Chmod { name } => self.chmod_entry(&name, &input),
                    // Trimmed, but an empty one is accepted. A note is the
                    // point of an archive, and refusing to take one without
                    // prose would be demanding it at the worst possible
                    // moment -- immediately before the risky change the
                    // archive is being taken against. The list says
                    // `(no note)`, and the note key fixes it later.
                    PromptKind::ArchiveNote { pane, root } => {
                        self.begin_archive(pane, PathBuf::from(root), input.trim());
                    }
                    PromptKind::EditArchiveNote { store, id } => {
                        self.set_archive_note(&store, &id, input.trim());
                    }
                }
            }
            Action::Cancel => {
                self.overlay = Overlay::None;
                if matches!(kind, PromptKind::Password { .. }) {
                    self.connecting = None;
                    self.host_key = None;
                    self.status = "cancelled".into();
                } else {
                    // Asking for a new note is what opened this screen, so
                    // declining to answer closes it again. A *correction* was
                    // asked for from the list, which is where cancelling it
                    // leaves you.
                    if matches!(kind, PromptKind::ArchiveNote { .. }) {
                        self.screen = Screen::Browser;
                    }
                    self.status.clear();
                }
            }
            _ => {}
        }
    }

    // ── Sync: plan, review, apply ────────────────────────────────────────

    /// Build a plan and put it on screen.
    ///
    /// Nothing is transferred here. The plan *is* the dry run, and the
    /// confirmation window is the only route to applying it -- which is why
    /// there is no "sync now" that skips this.
    pub fn begin_sync(&mut self, mode: SyncMode) {
        self.plan_scoped(mode, None, None);
    }

    /// [`Self::begin_sync`], with the option of naming the scope outright.
    ///
    /// `None` means "whatever the source pane has marked", which is what
    /// every sync key does. `Some` is for Enter on a file, which scopes to
    /// one row that may not be marked at all -- and which must not be
    /// widened to the marks, or pressing Enter on an unmarked file after
    /// marking others would sync the others.
    pub fn begin_sync_scoped(&mut self, mode: SyncMode, scope: Option<HashSet<String>>) {
        self.plan_scoped(mode, scope, None);
    }

    /// [`Self::begin_sync`] for watch mode, which reviews nothing.
    ///
    /// The change count travels with the walk so the message at the end can
    /// name it. By then the batch it came from is long gone, and over a
    /// remote the walk outlives the call that started it.
    fn begin_sync_unattended(&mut self, mode: SyncMode, changes: usize) {
        self.plan_scoped(mode, None, Some(changes));
    }

    fn plan_scoped(
        &mut self,
        mode: SyncMode,
        scope: Option<HashSet<String>>,
        unattended: Option<usize>,
    ) {
        // One walk at a time: both panes' backends are already out at the
        // first one, and a second would find stand-ins that refuse
        // everything.
        if self.planning_in_flight() {
            self.status = "already planning; wait for it or stop it".into();
            self.status_kind = StatusKind::Problem;
            return;
        }

        if !mode.is_implemented() {
            self.status = format!(
                "{} arrives in a later phase -- see docs/PLAN.md",
                mode.label()
            );
            return;
        }

        if matches!(mode, SyncMode::Bisync) {
            // Refused rather than widened. `sync::bisync` takes no scope, so
            // honouring one here is impossible and ignoring one would turn
            // "sync this file" into "sync both trees" -- the worst available
            // reading of a key the user pressed on one row. `sync_selected`
            // checks first and says it better; this is the backstop that
            // keeps a future caller from reintroducing the bug.
            if scope.is_some() {
                self.status = "a two-way sync cannot be narrowed to a selection".into();
                self.status_kind = StatusKind::Problem;
                return;
            }
            self.begin_bisync();
            return;
        }

        let direction = mode.direction();
        let source_index = direction.source;
        let dest_index = direction.dest();

        // Roots are the panes' current directories, so what gets synced is
        // what you are looking at. Using the bookmark's configured paths
        // instead would sync something other than what is on screen.
        let source_root = self.panes[source_index].path().to_path_buf();
        let dest_root = self.panes[dest_index].path().to_path_buf();

        if self.panes[source_index].is_ghost() || self.panes[dest_index].is_ghost() {
            self.status =
                "one pane is standing on a directory that does not exist; nothing to sync".into();
            self.status_kind = StatusKind::Problem;
            return;
        }

        let source_label = side_label(source_index).to_string();
        let dest_label = side_label(dest_index).to_string();

        // Exclude rules from the active profile. A bad pattern stops the plan
        // rather than being skipped: a filter that silently does nothing would
        // let `target/` be pushed to a web server.
        let filters = match self.resolve_filters(&source_root) {
            Ok(filters) => filters,
            Err(message) => {
                self.status = message;
                return;
            }
        };

        self.status = format!("planning {}...", mode.label());

        // Marks on the *source* pane narrow the plan to what was marked.
        //
        // The source side, not the focused one: "push these" has to mean the
        // files you marked in the pane they are being sent from, or marking
        // in the destination would silently scope a transfer by names that
        // have nothing to do with it.
        //
        // Cloned because the panes are borrowed mutably just below, and a
        // handful of file names is not worth restructuring the borrow for.
        let scope: Option<diff::Scope> = scope.or_else(|| {
            let marks = self.panes[source_index].marks();
            (!marks.is_empty()).then(|| marks.clone())
        });
        let scoped_names: Vec<String> = {
            let mut names: Vec<String> = scope.iter().flatten().cloned().collect();
            names.sort();
            names
        };

        let walk = {
            let config = self.config.clone();
            move |panes: &mut [Box<dyn Vfs>; 2], progress: &mut dyn progress::Progress| {
                // Split so both backends can be borrowed mutably at once, and
                // so each goes in by *role* while being lent and returned by
                // pane index -- the direction decides which is which.
                let (first, second) = panes.split_at_mut(1);
                let (source, dest) = if source_index == 0 {
                    (&mut first[0], &mut second[0])
                } else {
                    (&mut second[0], &mut first[0])
                };

                Walked::Planned(Box::new(diff::plan_with_filters(
                    diff::Endpoint {
                        fs: source.as_mut(),
                        root: &source_root,
                        label: source_label.clone(),
                    },
                    diff::Endpoint {
                        fs: dest.as_mut(),
                        root: &dest_root,
                        label: dest_label.clone(),
                    },
                    direction,
                    &config,
                    &filters,
                    scope.as_ref(),
                    progress,
                )))
            }
        };

        self.start_walk(
            format!("planning {}", mode.label()),
            Planned::OneWay {
                mode,
                scoped_names,
                unattended,
            },
            walk,
        );
    }

    /// Run a walk, on a worker thread where that buys anything.
    ///
    /// **Threaded when either pane has a session**, which is the case where a
    /// single listing can hold the walk for as long as a socket's stall
    /// timeout -- two minutes on a control connection -- and where doing that
    /// on the thread that draws is indistinguishable from a hang.
    ///
    /// **Inline when neither does.** Two local panes cannot block on a
    /// network; `read_dir` returns or it does not. A thread and a frame of
    /// latency to save nothing is the same bad trade `Pane::begin_reload`
    /// declines, and keeping the local case synchronous means the plan is
    /// ready by the time the key press returns.
    fn start_walk<W>(&mut self, label: String, next: Planned, walk: W)
    where
        W: FnOnce(&mut [Box<dyn Vfs>; 2], &mut dyn progress::Progress) -> Walked + Send + 'static,
    {
        if !self.panes.iter().any(|pane| pane.vfs.has_session()) {
            let mut local = [
                self.panes[0].lend("planning a sync"),
                self.panes[1].lend("planning a sync"),
            ];
            let walked = walk(&mut local, &mut progress::Silent);
            let [first, second] = local;
            self.panes[0].take_back(first);
            self.panes[1].take_back(second);

            self.finish_walk(walked, next);
            return;
        }

        let counts = Arc::new(progress::Counts::default());
        let (answer, receiver) = mpsc::channel();

        let mut lent = [
            self.panes[0].lend("planning a sync"),
            self.panes[1].lend("planning a sync"),
        ];

        // Detached, like the listing's thread and for the same reason:
        // nothing waits for it. If the receiving end has gone -- lazysync is
        // quitting -- the send fails and the thread drops both backends,
        // closing sessions nobody is listening to.
        let reporting = Arc::clone(&counts);
        thread::spawn(move || {
            let mut sink = progress::Shared::new(reporting);
            let walked = walk(&mut lent, &mut sink);
            let _ = answer.send((lent, walked));
        });

        self.status = format!("{label}...");
        self.status_kind = StatusKind::Note;
        self.planning = Some(Planning {
            answer: receiver,
            counts,
            since: Instant::now(),
            stop_asked: None,
            label,
            next,
        });
    }

    /// Whether a walk is out on a worker thread.
    pub const fn planning_in_flight(&self) -> bool {
        self.planning.is_some()
    }

    /// Why this protocol will not be opened, if it will not be.
    ///
    /// `None` when the protocol is fine or the setting allows it. The message
    /// names both the protocol and the way to permit it: a refusal that does
    /// not say how to say yes sends people editing files at random, and the
    /// case this exists for -- a legacy server that speaks nothing but plain
    /// FTP -- is real rather than hypothetical.
    pub fn insecure_refusal(&self, protocol: Protocol) -> Option<String> {
        if !protocol.is_insecure() || self.config.connection.allow_insecure {
            return None;
        }

        Some(format!(
            "{} sends the password and the files in the clear; set \
             connection.allow_insecure = true to use it, or use {} instead",
            protocol.scheme(),
            Protocol::Ftps.scheme()
        ))
    }

    /// Which mode built the plan on screen.
    ///
    /// The window needs it to say what it is showing. A push and a mirror
    /// produce windows that look alike when neither has deletions in it, and
    /// only one of them was ever going to.
    pub const fn plan_mode(&self) -> SyncMode {
        self.plan_mode
    }

    /// Ask the walk to stop; a second time, stop waiting for it.
    ///
    /// **The first press cannot interrupt a listing already in flight.**
    /// Nothing can: the thread is inside a blocking read on a socket, and the
    /// only thing that ends that is the server answering or the stall timeout
    /// expiring -- up to two minutes on a control connection. What the flag
    /// does is guarantee no further directory is begun. Between listings that
    /// is instant; inside one it is not, and a status line that said
    /// "cancelled" at that point would be claiming something untrue.
    ///
    /// **So a second press abandons the walk** rather than waiting for a
    /// server that may never answer. The thread cannot be killed -- Rust has
    /// no such thing, and killing a thread mid-socket would be worse than the
    /// wait -- so it is let go instead: the receiver is dropped, its eventual
    /// send fails, and the backends it was holding are dropped with it, which
    /// closes the sessions. The panes get fresh ones.
    ///
    /// That costs a reconnect, which is why it is the second press and not
    /// the first.
    pub fn stop_planning(&mut self) {
        let Some(planning) = &mut self.planning else {
            return;
        };

        // Pressed twice: do not wait out the rest of the grace period.
        if planning.counts.stopping() {
            self.abandon_planning();
            return;
        }

        planning.counts.stop();
        planning.stop_asked = Some(Instant::now());
    }

    /// How long a stop waits for the walk to agree before giving up on it.
    ///
    /// The walk checks the flag before each listing, so a healthy one stops
    /// within a directory -- which on this server is a second or two, and on
    /// a fast one is instant. A walk inside a listing that will not return
    /// never checks it at all, and *that* is the case this bounds: the key
    /// was pressed, a hundred seconds went by, and nothing happened.
    ///
    /// Five seconds is long enough not to abandon a walk that was simply
    /// mid-directory, and short enough that a stop feels like one.
    const GIVE_UP_AFTER: Duration = Duration::from_secs(5);

    /// Stop waiting for a walk that will not come back.
    fn abandon_planning(&mut self) {
        let Some(planning) = self.planning.take() else {
            return;
        };

        tracing::info!(
            "abandoned the {} after {:?}",
            planning.label,
            planning.since.elapsed()
        );

        // Each pane is holding a `Parked` that refuses everything, and the
        // real backend is on a thread nobody is listening to any more. A
        // local one costs nothing to rebuild; a session has to be reopened,
        // which is the price of not waiting.
        let mut reopened = Vec::new();
        for index in 0..self.panes.len() {
            if !self.panes[index].vfs.has_session() {
                self.panes[index].replace_vfs(Box::new(LocalFs::new()));
                self.panes[index].request_reload();
                continue;
            }

            match self.reconnect(index) {
                Ok(name) => reopened.push(format!("reopened {name}")),
                Err(e) => {
                    // Nothing to put back. Said on the pane rather than left
                    // as a stand-in that refuses every key with a message
                    // about a connection nobody is waiting for.
                    tracing::warn!("could not reopen pane {index}: {e}");
                    self.panes[index].fail(format!("{e}; reopen the connection to use this pane"));
                    reopened.push(e);
                }
            }
        }

        // Named for what was being waited on. An archive left half-written is
        // not cleared away here, deliberately: the thread that is filling it
        // is still alive and still writing, so the directory is not ours to
        // remove. Its `complete: false` is what the list reads to show it as
        // the remains of a run rather than as a restore point.
        let noun = match planning.next {
            Planned::Archive { .. } => "the archive",
            Planned::OneWay { .. } | Planned::Bisync { .. } => "the plan",
        };
        self.status = if reopened.is_empty() {
            format!("stopped waiting for {noun}")
        } else {
            format!("stopped waiting for {noun} -- {}", reopened.join(", "))
        };
        self.status_kind = StatusKind::Problem;
    }

    /// What to say while a walk is out.
    ///
    /// The counts are the part that has to be true: a spinner on its own says
    /// only that something is happening, and the question being asked of this
    /// line is whether anything still is.
    ///
    /// **It has to carry the stop key's acknowledgement too**, because this
    /// line displaces `status` for as long as the walk runs -- so a press
    /// that answered there would answer nowhere anyone could see. A stop key
    /// that produces no visible change is one you press again, harder, and
    /// then report as unresponsive.
    pub fn planning_status(&self) -> Option<String> {
        let planning = self.planning.as_ref()?;

        let directories = planning.counts.directories();
        let entries = planning.counts.entries();
        let waited = planning.since.elapsed().as_secs();
        let key = self.keys_for(&[Action::Cancel]);

        let mut line = if planning.counts.stopping() {
            // Named as waiting rather than as stopping, because that is what
            // it is doing: the walk starts no new listing, and the one it is
            // inside ends when the server answers or the socket gives up.
            //
            // **With a number on it**, because an unbounded "waiting" is what
            // a stop key that appears not to work looks like. The wait is
            // bounded now -- see `GIVE_UP_AFTER` -- so the line counts it
            // down rather than asking for patience of unknown length.
            let left = planning.stop_asked.map_or(Self::GIVE_UP_AFTER, |asked| {
                Self::GIVE_UP_AFTER.saturating_sub(asked.elapsed())
            });

            format!(
                "stopping the {} -- waiting for the server, giving up in {}s",
                planning.label,
                left.as_secs() + u64::from(left.subsec_millis() > 0)
            )
        } else {
            format!("{}...", planning.label)
        };

        match (directories, entries) {
            (_, 0) => {}
            (0 | 1, entries) => line.push_str(&format!("  {entries} entries")),
            (dirs, entries) => line.push_str(&format!("  {entries} entries in {dirs} directories")),
        }
        if waited > 0 {
            line.push_str(&format!("  {waited}s"));
        }

        // What to press *next* -- which is a different key once the first
        // press has been made, and the one worth naming when the wait is the
        // complaint.
        if planning.counts.stopping() {
            match (&key, self.keys_for(&[Action::Quit])) {
                (Some(stop), Some(quit)) => {
                    line.push_str(&format!("  ({stop} again to give up on it, {quit} quits)"));
                }
                (Some(stop), None) => line.push_str(&format!("  ({stop} again to give up on it)")),
                (None, Some(quit)) => line.push_str(&format!("  ({quit} quits)")),
                (None, None) => {}
            }
        } else if let Some(stop) = key {
            line.push_str(&format!("  ({stop} to stop)"));
        }

        Some(line)
    }

    /// Take the backends back if the walk has landed. `true` once it has.
    pub fn collect_plan(&mut self) -> bool {
        let Some(planning) = &mut self.planning else {
            return true;
        };

        // A stop that the walk has not acted on within the grace period is
        // one it is never going to act on: it is inside a listing, and
        // nothing short of that socket's own timeout ends it. Waiting longer
        // only makes the key look broken -- which is how it was reported,
        // with a hundred seconds of waiting after the press.
        if planning
            .stop_asked
            .is_some_and(|asked| asked.elapsed() >= Self::GIVE_UP_AFTER)
        {
            self.abandon_planning();
            return true;
        }

        match planning.answer.try_recv() {
            Ok((lent, walked)) => {
                let Some(planning) = self.planning.take() else {
                    return true;
                };
                let [first, second] = lent;
                self.panes[0].take_back(first);
                self.panes[1].take_back(second);

                self.finish_walk(walked, planning.next);
                true
            }
            Err(mpsc::TryRecvError::Empty) => false,
            // The worker died without sending -- a panic in the walk. The
            // backends went with it, so the panes are left holding stand-ins
            // that refuse everything, and saying so is better than a browser
            // that looks fine and answers nothing.
            Err(mpsc::TryRecvError::Disconnected) => {
                self.planning = None;
                self.status = "the plan failed; reopen the connection".into();
                self.status_kind = StatusKind::Problem;
                true
            }
        }
    }

    /// What the walk produced, once it is back on the main thread.
    fn finish_walk(&mut self, walked: Walked, next: Planned) {
        match (walked, next) {
            (
                Walked::Planned(plan),
                Planned::OneWay {
                    mode,
                    scoped_names,
                    unattended,
                },
            ) => self.finish_one_way(*plan, mode, &scoped_names, unattended),
            (
                Walked::Planned(plan),
                Planned::Bisync {
                    local_root,
                    remote_key,
                    first_run,
                },
            ) => self.finish_bisync(*plan, &local_root, &remote_key, first_run),
            (Walked::Archived(outcome), Planned::Archive { meta }) => {
                self.finish_archive(&meta, *outcome);
            }
            // The walk and what to do with it are chosen by the same call, so
            // these cannot disagree unless lazysync is wrong about itself.
            // Logged rather than panicked: the walk has already finished, the
            // panes are already back, and taking the program down over a
            // bookkeeping mismatch would lose more than it reports.
            (walked, next) => tracing::error!(
                "a {} walk came back as something to {}",
                match walked {
                    Walked::Planned(_) => "planning",
                    Walked::Archived(_) => "archiving",
                },
                match next {
                    Planned::OneWay { .. } => "plan one way",
                    Planned::Bisync { .. } => "bisync",
                    Planned::Archive { .. } => "archive",
                }
            ),
        }
    }

    fn finish_one_way(
        &mut self,
        mut plan: Plan,
        mode: SyncMode,
        scoped_names: &[String],
        unattended: Option<usize>,
    ) {
        // The walk stopped itself: the session died part way through. The
        // plan covers whatever was read before that and nothing after, so it
        // is thrown away rather than shown -- the alternative is a window
        // offering to upload a tree because the listings it was compared
        // against failed.
        //
        // Reported as a problem rather than an answer, because nothing the
        // user did caused it and there is something to do about it: the
        // keepalive reconnects, and planning again then works.
        if let Some(why) = plan.aborted {
            self.status = format!("{} stopped -- {why}", mode.label());
            self.status_kind = StatusKind::Problem;
            return;
        }

        if plan.cancelled {
            // Nothing was read that can be trusted as a whole, so nothing is
            // shown. Said out loud, because a sync key that silently returned
            // you to the browser would read as the key having failed.
            self.status = format!("{} cancelled -- nothing was scanned", mode.label());
            self.status_kind = StatusKind::Answer;
            return;
        }

        safety::check(&mut plan, &self.safety());

        // Watch mode decided to sync before any of this existed, and decides
        // what to do with the result itself: `auto` applies without asking,
        // `batch` opens the window. Split out because the rest of this
        // function is about a plan somebody is looking at.
        if let Some(changes) = unattended {
            self.finish_watched(plan, mode, changes);
            return;
        }

        if plan.is_empty() && plan.unreadable.is_empty() {
            let answer = nothing_to_do(mode, scoped_names, plan.method, &self.config);

            // Marking a file and being told there is nothing to do is the one
            // case where the skipped list is the whole point of the window.
            // You marked that file because you had a reason to think it
            // changed, and the comparison -- which over FTP is a byte count
            // and nothing else -- disagreed. A status line saying so leaves
            // no way to act on it; the window puts the row in front of you
            // with both sides' numbers on it and `space` to send it anyway.
            //
            // Only for a scoped plan. A whole directory that matches really
            // is nothing to do, and opening a window on two hundred `=` rows
            // every time a tree is already in sync would make the answer to
            // "is there anything to do" a screen to dismiss.
            if scoped_names.is_empty() || !plan.has_skipped() {
                self.status = answer;
                self.status_kind = StatusKind::Answer;
                return;
            }

            // Unfolded regardless of `confirm.fold_skipped`: that setting is
            // about keeping a long identical list out of the way of the
            // actionable part of a plan, and here it is the only part there
            // is.
            self.plan_mode = mode;
            self.folded = Vec::new();
            self.plan = Some(plan);
            self.plan_cursor = self.first_skipped_line();
            self.screen = Screen::Confirm;
            self.status = format!("{answer}; {} sends it anyway", self.force_key());
            self.status_kind = StatusKind::Answer;
            return;
        }

        // `fold_skipped` keeps a long identical list out of the way of the
        // actionable part of a plan. A *scoped* plan has no such list: every
        // row in it is a file somebody marked, and the one judged identical
        // is the one they are most likely to be asking about -- they marked
        // three files, two are in front of them, and the third is behind a
        // fold whose heading says "identical" about a file they just edited.
        // Folding it there hides the answer to the question the keystroke
        // asked.
        let scoped = plan.scoped_to.is_some();
        let skipped = plan.count(Section::Skipped);

        self.plan_mode = mode;
        self.plan_cursor = 0;
        self.folded = if self.config.confirm.fold_skipped && !scoped {
            vec![Section::Skipped]
        } else {
            Vec::new()
        };
        self.plan = Some(plan);
        self.screen = Screen::Confirm;

        // And say so, because the row is now on screen but its heading reads
        // "Skipped, identical", which is the window agreeing that nothing
        // will happen to it rather than offering the way out.
        self.status = match (scoped, skipped) {
            (true, 0) => String::new(),
            (true, 1) => format!(
                "1 marked item is already in sync -- {} sends it anyway",
                self.force_key()
            ),
            (true, many) => format!(
                "{many} marked items are already in sync -- {} sends them anyway",
                self.force_key()
            ),
            _ => String::new(),
        };
        self.status_kind = StatusKind::Answer;
    }

    /// The window line of the first row judged identical, for the cursor.
    ///
    /// Zero -- the top -- if there is none, which cannot happen on the path
    /// that calls this but is the right answer anyway.
    fn first_skipped_line(&self) -> usize {
        let Some(plan) = &self.plan else {
            return 0;
        };

        let entries = confirm::entries(plan, &self.folded);
        entries
            .iter()
            .position(|entry| {
                matches!(entry, confirm::Entry::Row { row, .. } if row.action == PlanAction::Skip)
            })
            .unwrap_or(0)
    }

    /// What to call the key that forces a transfer, in a sentence.
    ///
    /// From the keymap rather than written out, for the same reason the
    /// window's hints are: telling somebody who has rebound `ToggleRow` to
    /// press `space` is telling them to press a key that does something else.
    fn force_key(&self) -> String {
        hint::key_for(self.keymaps.get(Mode::Confirm), Action::ToggleRow)
            .unwrap_or_else(|| "space".to_string())
    }

    /// Plan a two-way sync.
    ///
    /// Separate from [`App::begin_sync`] because it is symmetric: there is no
    /// source pane to arrange the arguments around, and the extra input is the
    /// stored snapshot rather than a direction.
    fn begin_bisync(&mut self) {
        let local_root = self.panes[0].path().to_path_buf();
        let remote_root = self.panes[1].path().to_path_buf();

        if self.panes[0].is_ghost() || self.panes[1].is_ghost() {
            self.status =
                "one pane is standing on a directory that does not exist; nothing to sync".into();
            self.status_kind = StatusKind::Problem;
            return;
        }

        let filters = match self.resolve_filters(&local_root) {
            Ok(filters) => filters,
            Err(message) => {
                self.status = message;
                return;
            }
        };

        // The snapshot is keyed by the pair of roots, including the remote's
        // display form -- so the same local directory bisynced against two
        // different servers keeps two histories rather than confusing them.
        let remote_key = self.panes[1].vfs.display_path(&remote_root);
        let snapshot = Snapshot::load(&local_root, &remote_key);
        let first_run = snapshot.is_first_run();

        let walk = {
            let config = self.config.clone();
            let local_root = local_root.clone();
            move |panes: &mut [Box<dyn Vfs>; 2], progress: &mut dyn progress::Progress| {
                let (first, second) = panes.split_at_mut(1);
                Walked::Planned(Box::new(bisync::plan(
                    diff::Endpoint {
                        fs: first[0].as_mut(),
                        root: &local_root,
                        label: side_label(0).to_string(),
                    },
                    diff::Endpoint {
                        fs: second[0].as_mut(),
                        root: &remote_root,
                        label: side_label(1).to_string(),
                    },
                    &snapshot,
                    &config,
                    &filters,
                    progress,
                )))
            }
        };

        self.start_walk(
            "planning bisync".to_string(),
            Planned::Bisync {
                local_root,
                remote_key,
                first_run,
            },
            walk,
        );
    }

    /// What a finished bisync walk turns into.
    fn finish_bisync(
        &mut self,
        mut plan: Plan,
        local_root: &Path,
        remote_key: &str,
        first_run: bool,
    ) {
        // No snapshot in either case, for the same reason: a snapshot claims
        // the two trees were examined and agreed, and neither of these
        // examined more than part of one.
        if let Some(why) = plan.aborted {
            self.status = format!("bisync stopped -- {why}");
            self.status_kind = StatusKind::Problem;
            return;
        }

        if plan.cancelled {
            self.status = "bisync cancelled -- nothing was scanned".into();
            self.status_kind = StatusKind::Answer;
            return;
        }

        safety::check(&mut plan, &self.safety());

        if plan.is_empty() && plan.unreadable.is_empty() {
            // Still record the snapshot: the trees agree, and saying so is
            // what lets the *next* run tell a deletion from a creation. A
            // first bisync of two already-identical trees would otherwise
            // stay a first run for ever, never able to propagate a deletion.
            self.store_snapshot(local_root, remote_key, &plan);
            self.status = "nothing to bisync -- the trees already match".into();
            self.status_kind = StatusKind::Answer;
            return;
        }

        self.bisync_snapshot = Some((local_root.to_path_buf(), remote_key.to_string()));
        self.open_plan(plan, SyncMode::Bisync);

        self.status = if first_run {
            // Said out loud, because the run behaves differently and the
            // difference is a safety property rather than a detail.
            "first bisync of this pair: nothing will be deleted, since a file on one side only \
             is as likely to be new as removed"
                .into()
        } else {
            String::new()
        };
    }

    /// Let one named row through `safety.protect`, for this plan only.
    ///
    /// Answered from the question `P` asks, so by the time this runs the user
    /// has read the path and the pattern. The flag lives on the row and the
    /// plan is thrown away at the end of the run, so there is nothing here
    /// that can leak into the next one -- and `safety::check` re-reads it on
    /// every inclusion change, which is what keeps the override from being
    /// undone by the next keystroke.
    fn override_protect(&mut self, path: &Path) {
        let safety = self.safety();
        let Some(plan) = &mut self.plan else {
            return;
        };

        let Some(row) = plan.rows.iter_mut().find(|row| row.path == path) else {
            // The plan was replaced while the question was up. Saying so is
            // better than silently overriding nothing.
            self.status = format!("{} is no longer in this plan", path.display());
            self.status_kind = StatusKind::Problem;
            return;
        };

        let pattern = row.protected.clone().unwrap_or_default();
        row.overridden = true;
        // Being overridden does not include the row -- it stops protect from
        // forcing it out. Including it is what the user asked for by pressing
        // `P`, though, so the keystroke does the whole thing rather than
        // leaving a row that looks released and is still excluded.
        row.included = true;
        safety::check(plan, &safety);

        self.status = format!(
            "{} will be written despite safety.protect ({pattern}) -- recorded in the log",
            path.display()
        );
        self.status_kind = StatusKind::Answer;
    }

    /// Settle the conflict under the cursor.
    fn resolve_conflict(&mut self, resolution: Resolution) {
        // Read before the plan is borrowed mutably, not because the rails
        // could change underneath -- they cannot -- but because `&mut plan`
        // holds `self` for the rest of the function.
        let safety = self.safety();
        let Some(plan) = &mut self.plan else {
            return;
        };

        let entries = confirm::entries(plan, &self.folded);
        let Some(index) = confirm::row_at(&entries, self.plan_cursor) else {
            return;
        };

        let Some(row) = plan.rows.get_mut(index) else {
            return;
        };
        if !matches!(row.action, PlanAction::Conflict) {
            self.status = "that row is not a conflict".into();
            return;
        }

        row.resolution = Some(resolution);
        let path = row.path.clone();

        // Re-check safety: resolving a conflict can turn it into a write, and
        // a plan that was under the delete limit before a decision may not be
        // after it.
        safety::check(plan, &safety);

        let left = plan.undecided().count();
        self.status = if left > 0 {
            format!(
                "{}: {} -- {left} conflict{} still undecided",
                path.display(),
                resolution.label(),
                if left == 1 { "" } else { "s" }
            )
        } else {
            format!("{}: {}", path.display(), resolution.label())
        };
    }

    /// Record the agreed state of a pair after a bisync.
    ///
    /// Three kinds of row contribute. Rows already in agreement are recorded
    /// from the plan. Rows a run actually transferred are **re-stated on the
    /// side that was written**, because what landed there is not always what
    /// was sent: a backend that cannot set a modification time gives the file
    /// its own, and recording the source's instead would make the next run see
    /// an edit that never happened -- on a two-way sync, a phantom conflict.
    /// Rows that were deleted leave the history entirely.
    ///
    /// A row the run *failed* on is recorded nowhere. Claiming agreement for a
    /// file that did not transfer is the one entry that could cause real loss:
    /// the next run would read the still-present difference as a fresh edit and
    /// could propagate it the wrong way.
    fn store_snapshot(&mut self, local_root: &Path, remote_key: &str, plan: &Plan) {
        let mut snapshot = Snapshot::load(local_root, remote_key);

        // What the last run managed, by path. Absent when no transfer ran --
        // the trees already agreed -- in which case every `Skip` row still
        // deserves recording.
        let outcomes: std::collections::HashMap<&Path, &Outcome> = self
            .last_report
            .as_ref()
            .map(|report| {
                report
                    .applied
                    .iter()
                    .map(|a| (a.path.as_path(), &a.outcome))
                    .collect()
            })
            .unwrap_or_default();

        let local_root_owned = local_root.to_path_buf();
        let remote_root = self.panes[1].path().to_path_buf();

        for row in &plan.rows {
            let outcome = outcomes.get(row.path.as_path()).copied();

            match row.action {
                PlanAction::Skip => {
                    if let (Some(local), Some(remote)) = (row.side_of(0), row.side_of(1)) {
                        snapshot.insert(
                            &row.path,
                            Record {
                                local_size: local.size,
                                local_mtime: local.mtime,
                                remote_size: remote.size,
                                remote_mtime: remote.mtime,
                            },
                        );
                    }
                }

                PlanAction::Create | PlanAction::Overwrite | PlanAction::Conflict => {
                    // Only if it actually transferred.
                    if !matches!(outcome, Some(Outcome::Transferred { .. })) {
                        continue;
                    }

                    let target = crate::sync::transfer::written_pane(row);
                    let (root, other_root) = if target == 0 {
                        (&local_root_owned, &remote_root)
                    } else {
                        (&remote_root, &local_root_owned)
                    };
                    let _ = other_root;

                    let (first, second) = self.panes.split_at_mut(1);
                    let pane = if target == 0 {
                        &mut first[0]
                    } else {
                        &mut second[0]
                    };

                    let Ok(landed) = pane.vfs.stat(&root.join(&row.path)) else {
                        // Could not confirm what is there, so nothing is
                        // claimed about it. The next run will compare the
                        // files themselves, which is the honest fallback.
                        continue;
                    };

                    let sent = row.side_of(1 - target);
                    let (Some(sent), landed) = (sent, PlanSide::from_entry(&landed)) else {
                        continue;
                    };

                    let record = if target == 0 {
                        Record {
                            local_size: landed.size,
                            local_mtime: landed.mtime,
                            remote_size: sent.size,
                            remote_mtime: sent.mtime,
                        }
                    } else {
                        Record {
                            local_size: sent.size,
                            local_mtime: sent.mtime,
                            remote_size: landed.size,
                            remote_mtime: landed.mtime,
                        }
                    };
                    snapshot.insert(&row.path, record);
                }

                // Gone from the pair, so gone from its history. Recorded only
                // when the deletion actually happened.
                PlanAction::Delete => {
                    if outcome.is_none()
                        || matches!(
                            outcome,
                            Some(Outcome::Deleted | Outcome::MovedToBackup { .. })
                        )
                    {
                        snapshot.remove(&row.path);
                    }
                }

                PlanAction::CreateDir => {}
            }
        }

        if let Err(e) = snapshot.save(chrono::Utc::now()) {
            // Not fatal, but it does mean the next run is another first run,
            // so it is worth saying rather than logging quietly.
            self.status = format!("the sync ran, but its state could not be saved: {e}");
        }
    }

    /// Compile the exclude rules for the active profile.
    fn resolve_filters(&self, source_root: &Path) -> Result<Filters, String> {
        let Some(profile) = self
            .active_profile
            .as_ref()
            .and_then(|name| self.config.profiles.get(name))
        else {
            return Ok(Filters::default());
        };

        let mut patterns = profile.exclude.clone();

        if profile.respect_gitignore {
            // The sync root's own `.gitignore` only. Nested ones would need
            // per-directory rule stacks, which is a bigger piece of work than
            // it looks and is not worth half-doing: this covers the case
            // people actually mean, and the status line says what was loaded.
            let path = source_root.join(".gitignore");
            match std::fs::read_to_string(&path) {
                Ok(text) => patterns.extend(text.lines().map(str::to_owned)),
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
                Err(e) => {
                    tracing::debug!("could not read {}: {e}", path.display());
                }
            }
        }

        Filters::parse(&patterns).map_err(|e| e.to_string())
    }

    /// The browser keys bound to `actions`, as `sp or sl`.
    ///
    /// `None` when none of them is bound, so a message naming an alternative
    /// drops the clause rather than pointing at a key that does nothing.
    fn keys_for(&self, actions: &[Action]) -> Option<String> {
        let keys: Vec<String> = actions
            .iter()
            .filter_map(|action| hint::key_for(self.keymaps.get(Mode::Browser), *action))
            .collect();

        match keys.as_slice() {
            [] => None,
            [only] => Some(only.clone()),
            [rest @ .., last] => Some(format!("{} or {last}", rest.join(", "))),
        }
    }

    /// Plan using the active profile's own mode.
    ///
    /// The point of a profile is not having to remember which direction a
    /// given connection syncs in.
    pub fn begin_profile_sync(&mut self) {
        let Some(name) = self.active_profile.clone() else {
            // Named from the keymap rather than spelled out: this message
            // used to say "use sp, sl or sm", which is wrong for anybody who
            // rebound them -- the same failure `ui::hint` exists to prevent.
            let mut message =
                String::from("this connection has no sync profile; set one in its editor");
            if let Some(keys) = self.keys_for(&[Action::SyncPush, Action::SyncPull]) {
                message.push_str(&format!(", or sync one way with {keys}"));
            }
            self.status = message;
            return;
        };
        let Some(profile) = self.config.profiles.get(&name) else {
            self.status = format!("no [profiles.{name}] in config.toml");
            return;
        };

        let mode = profile.mode;
        self.status = format!("profile {name}: {}", mode.label());
        self.begin_sync(mode);
    }

    fn handle_confirm(&mut self, action: Action) {
        // Read before `&mut self.plan` borrows `self` for the rest of the
        // function; see `resolve_conflict`.
        let safety = self.safety();
        // A yes/no question on top of this window is `Mode::Question` and is
        // dispatched there, so nothing about it is handled here.
        let Some(plan) = &mut self.plan else {
            self.screen = Screen::Browser;
            return;
        };

        let entries = confirm::entries(plan, &self.folded);
        let last = entries.len().saturating_sub(1);

        match action {
            Action::MoveDown => self.plan_cursor = (self.plan_cursor + 1).min(last),
            Action::MoveUp => self.plan_cursor = self.plan_cursor.saturating_sub(1),
            Action::HalfPageDown | Action::PageDown => {
                self.plan_cursor = (self.plan_cursor + 10).min(last);
            }
            Action::HalfPageUp | Action::PageUp => {
                self.plan_cursor = self.plan_cursor.saturating_sub(10);
            }
            Action::MoveTop => self.plan_cursor = 0,
            Action::MoveBottom => self.plan_cursor = last,

            Action::ToggleRow => {
                // Set while `plan` is borrowed, said once it is not.
                let mut refusal = None;

                if let Some(index) = confirm::row_at(&entries, self.plan_cursor) {
                    // On a row the comparison called identical there is
                    // nothing to include or exclude -- it does nothing either
                    // way -- so `space` there means "send it anyway", and on
                    // a row already forced it means "never mind". Everywhere
                    // else it keeps its ordinary meaning; `Plan::force` says
                    // so by returning false.
                    if plan.force(index) {
                        let row = &plan.rows[index];
                        let (forced, name, section) =
                            (row.is_forced(), row.path.clone(), row.action.section());

                        // The row has just moved from one section to another,
                        // so the cursor follows it rather than staying on a
                        // line that is now a different file -- and the
                        // section it landed in is unfolded, since a row that
                        // vanishes on the keystroke meant to act on it reads
                        // as the keystroke having gone wrong.
                        self.folded.retain(|s| *s != section);
                        let moved = confirm::entries(plan, &self.folded);
                        if let Some(line) = confirm::line_of_row(&moved, index) {
                            self.plan_cursor = line;
                        }

                        let name = name.display();
                        self.status = if forced {
                            format!("{name} will be sent anyway -- nothing says it changed")
                        } else {
                            format!("{name} back to skipped")
                        };
                        self.status_kind = StatusKind::Answer;
                    } else {
                        if !plan.toggle(index) {
                            // The one row `space` will not move. Named with
                            // the pattern that holds it, because "protected"
                            // on its own sends somebody reading their whole
                            // config to find out which line they are
                            // arguing with.
                            let row = &plan.rows[index];
                            // And the way past it, read off the live keymap
                            // rather than written in: `P` is a default, and a
                            // message naming a key somebody rebound is worse
                            // than no message.
                            let override_key = crate::ui::hint::key_for(
                                self.keymaps.get(Mode::Confirm),
                                Action::OverrideProtect,
                            );
                            refusal = row.protected.as_ref().map(|pattern| {
                                let path = row.path.display();
                                match &override_key {
                                    Some(key) => format!(
                                        "{path} is protected by safety.protect ({pattern}) -- \
                                         {key} overrides it for this plan"
                                    ),
                                    None => {
                                        format!("{path} is protected by safety.protect ({pattern})")
                                    }
                                }
                            });
                        }
                    }
                    // Re-check: excluding deletions can bring a refused plan
                    // back under the limit, and a refusal that will not clear
                    // is a dead end.
                    safety::check(plan, &safety);
                } else if let Some(section) = confirm::section_at(&entries, self.plan_cursor) {
                    // On a heading, space folds -- the obvious thing to want.
                    self.toggle_fold(section);
                }

                if let Some(why) = refusal {
                    self.status = why;
                    self.status_kind = StatusKind::Problem;
                }
            }
            Action::AllRows => {
                plan.set_all(true);
                safety::check(plan, &safety);
            }
            Action::InvertRows => {
                plan.invert();
                safety::check(plan, &safety);
            }
            Action::OnlyRow => {
                if let Some(index) = confirm::row_at(&entries, self.plan_cursor) {
                    plan.only(index);
                    safety::check(plan, &safety);
                }
            }

            Action::OverrideProtect => {
                // Read before the question is composed, because asking about
                // "the row under the cursor" and then acting on it are two
                // different moments.
                let row = confirm::row_at(&entries, self.plan_cursor)
                    .and_then(|index| plan.rows.get(index))
                    .map(|row| (row.path.clone(), row.protected.clone(), row.overridden));

                match row {
                    // Putting the rail back needs no question: it is the safe
                    // direction, and a dialog in front of it would teach
                    // people to answer dialogs about protect without reading
                    // them.
                    Some((path, Some(pattern), true)) => {
                        if let Some(row) = plan.rows.iter_mut().find(|row| row.path == path) {
                            row.overridden = false;
                        }
                        safety::check(plan, &safety);
                        self.status = format!("{} is protected again ({pattern})", path.display());
                        self.status_kind = StatusKind::Answer;
                    }
                    Some((path, Some(pattern), false)) => {
                        // The question quotes both, because the decision is
                        // about the pattern as much as the file: the answer
                        // to "may I write this one file" is often yes when
                        // the answer to "may I stop protecting credentials"
                        // is no.
                        self.overlay = Overlay::Question(Question::new(
                            format!(
                                "Override safety.protect for {}? It is held by {pattern}, and \
                                 this applies to this plan only.",
                                path.display()
                            ),
                            Pending::OverrideProtect { path },
                            Pending::Nothing,
                        ));
                    }
                    Some((path, None, _)) => {
                        self.status = format!("{} is not protected by anything", path.display());
                        self.status_kind = StatusKind::Problem;
                    }
                    None => {}
                }
            }

            Action::FoldSection => {
                if let Some(section) = confirm::section_at(&entries, self.plan_cursor) {
                    if !self.folded.contains(&section) {
                        self.folded.push(section);
                    }
                }
            }
            Action::UnfoldSection => {
                if let Some(section) = confirm::section_at(&entries, self.plan_cursor) {
                    self.folded.retain(|s| *s != section);
                }
            }

            Action::ResolveKeepLocal => self.resolve_conflict(Resolution::KeepLocal),
            Action::ResolveKeepRemote => self.resolve_conflict(Resolution::KeepRemote),
            Action::ResolveKeepBoth => self.resolve_conflict(Resolution::KeepBoth),
            Action::ResolveSkip => self.resolve_conflict(Resolution::Skip),

            Action::Checksum => {
                self.status = "re-checking by checksum arrives in a later phase".into();
            }
            Action::DiffRow => {
                self.status = "inline diffs arrive in a later phase".into();
            }

            Action::Apply => self.confirm_apply(),

            Action::Cancel => {
                self.plan = None;
                self.screen = Screen::Browser;
                self.status = "cancelled -- nothing was transferred".into();
            }
            Action::Help => self.overlay = Overlay::Help { scroll: 0 },
            Action::Quit => self.should_quit = true,
            _ => {}
        }
    }

    fn toggle_fold(&mut self, section: Section) {
        if self.folded.contains(&section) {
            self.folded.retain(|s| *s != section);
        } else {
            self.folded.push(section);
        }
    }

    /// `y` in the confirmation window.
    ///
    /// A plan that deletes anything gets a second question. Not ceremony: the
    /// first keystroke agrees to a screenful of rows, and the one irreversible
    /// part of that deserves to be named on its own.
    fn confirm_apply(&mut self) {
        let Some(plan) = &self.plan else { return };

        if let Some(refusal) = &plan.refusal {
            self.status = refusal.clone();
            return;
        }
        if !plan.can_apply() {
            self.status = "nothing included -- press a to include everything".into();
            return;
        }

        let totals = plan.totals();
        let policy = DeletePolicy::from_config(&self.config.safety);

        if totals.deletes > 0 && matches!(policy, DeletePolicy::Remove) {
            // Which side is named has to come from the rows, not from the
            // mode: a bisync deletes on whichever side the file was removed
            // from, and can do both in one plan. Naming one side there would
            // understate what is about to happen.
            let mut panes: Vec<usize> = plan.destructive_rows().map(|r| r.target_pane).collect();
            panes.sort_unstable();
            panes.dedup();

            let where_ = match panes.as_slice() {
                [pane] => format!("the {} side", side_label(*pane)),
                _ => "both sides".to_string(),
            };

            self.overlay = Overlay::Question(Question::new(
                format!(
                    "Permanently delete {} file(s) on {where_}? This cannot be undone.",
                    totals.deletes,
                ),
                Pending::ApplyPlan,
                Pending::Nothing,
            ));
            return;
        }

        self.apply_plan();
    }

    /// Hand the plan to the transfer queue and show the progress screen.
    ///
    /// Returns immediately. The main loop drives [`Transfer::step`] between
    /// frames, which is what makes the progress bar move and `esc` work --
    /// phase 3 applied the whole plan in one blocking call and the UI was
    /// frozen for the duration.
    fn apply_plan(&mut self) {
        let Some(plan) = self.plan.take() else { return };

        // **Check the session is still there before writing anything.**
        //
        // A plan is read by a human, and reading takes as long as it takes --
        // minutes, for a plan with a hundred and fifty deletions in it. The
        // walk that built it may have run for minutes more. A server is free
        // to drop an idle control connection in that window, and the first
        // this used to be noticed was the first row of the run failing, by
        // which point the answer on screen was a failure rather than a sync.
        //
        // One round trip, against a transfer: free. And it is the moment
        // where reopening is harmless -- nothing has been written yet, so a
        // reconnect here costs nothing and loses nothing.
        self.refresh_sessions();

        let settings = TransferSettings::from_config(&self.config);
        let endpoints = self.external_endpoints();
        let preference = self.active_executor();

        let (tool, unusable) = delegate::choose(preference, &plan, &endpoints);

        // A *named* executor that cannot run says so. `auto` says nothing,
        // because falling back to the native engine is what auto means --
        // whereas `executor = "rsync"` silently doing something else is how a
        // bandwidth-limited link ends up saturated.
        if let Some(why) = unusable {
            self.status = format!("{} not used: {why}", preference.label());
        }

        self.transfer_engine = tool.map_or("native", delegate::Tool::label);

        self.transfer = Some(match tool {
            Some(tool) => {
                match Transfer::delegated(plan.clone(), settings.clone(), tool, &endpoints, &[]) {
                    Ok(transfer) => {
                        if self.status.is_empty() {
                            self.status = format!("transferring with {}", tool.label());
                        }
                        transfer
                    }
                    Err(e) => {
                        // Spawning is the only part that can fail before any
                        // bytes move, so falling back loses nothing.
                        self.status = format!(
                            "{} could not start ({e}); using the native engine",
                            tool.label()
                        );
                        self.transfer_engine = "native";
                        Transfer::new(plan, settings)
                    }
                }
            }
            None => Transfer::new(plan, settings),
        });

        self.screen = Screen::Transfer;
    }

    /// Open the audit log.
    fn open_log(&mut self) {
        // Read fresh. `lazysync sync` from cron appends to the same file, so
        // a copy cached at startup would be missing exactly the runs nobody
        // watched -- which are the ones worth looking at.
        self.audit_entries = crate::sync::audit::recent(500);
        self.log_cursor = 0;
        self.screen = Screen::Log;
        self.status = if self.audit_entries.is_empty() {
            "nothing recorded yet".into()
        } else {
            format!("{} run(s) recorded", self.audit_entries.len())
        };
    }

    /// The audit log's keys.
    fn handle_log(&mut self, action: Action) {
        let last = self.audit_entries.len().saturating_sub(1);
        match action {
            Action::MoveDown => self.log_cursor = (self.log_cursor + 1).min(last),
            Action::MoveUp => self.log_cursor = self.log_cursor.saturating_sub(1),
            Action::MoveTop => self.log_cursor = 0,
            Action::MoveBottom => self.log_cursor = last,
            Action::HalfPageDown | Action::PageDown => {
                self.log_cursor = (self.log_cursor + 10).min(last);
            }
            Action::HalfPageUp | Action::PageUp => {
                self.log_cursor = self.log_cursor.saturating_sub(10);
            }
            Action::Cancel => {
                self.screen = Screen::Browser;
                self.status.clear();
            }
            Action::Help => self.overlay = Overlay::Help { scroll: 0 },
            _ => {}
        }
    }

    // ── Archives ─────────────────────────────────────────────────────────

    /// The safety rails as they apply right now.
    ///
    /// The configured ones, plus whatever the open connection adds to
    /// `protect`. Built here rather than threaded through `safety::check`'s
    /// signature so that every caller -- and there are six, one per way of
    /// changing which rows are included -- cannot get it wrong by forgetting
    /// an argument.
    fn safety(&self) -> crate::config::Safety {
        if self.bookmark_protect.is_empty() {
            return self.config.safety.clone();
        }

        let mut safety = self.config.safety.clone();
        safety.protect.extend(self.bookmark_protect.iter().cloned());
        safety
    }

    /// The store a new archive goes into.
    fn archive_store(&self) -> ArchiveStore {
        ArchiveStore::new(self.archive_dir())
    }

    /// Where an archive taken *now* would go.
    ///
    /// The open bookmark's override, then `[archive] dir`. Shown in the
    /// archive screen's header for the reason the audit log shows its own
    /// path: archives are the largest thing lazysync writes, and somebody
    /// looking at that screen should not have to read a config file to find
    /// out which directory is filling up.
    pub fn archive_dir(&self) -> PathBuf {
        self.bookmark_archive_dir
            .clone()
            .unwrap_or_else(|| self.config.archive.resolved_dir())
    }

    /// Every store an archive could be in.
    ///
    /// The configured one, plus every directory any saved bookmark names --
    /// whether or not that bookmark is open, and whether or not it is the one
    /// in front of you. A per-connection override splits the store, and a
    /// split store is only safe if the screen that lists archives lists all
    /// of them: otherwise taking an archive under one connection and looking
    /// for it under another finds nothing, which is indistinguishable from
    /// having lost it.
    ///
    /// Deduplicated, because the common arrangement is several bookmarks
    /// naming the same place, and an archive listed twice is an archive you
    /// might delete twice.
    fn archive_stores(&self) -> Vec<ArchiveStore> {
        let mut dirs = vec![self.archive_dir(), self.config.archive.resolved_dir()];
        dirs.extend(
            self.store
                .bookmarks
                .iter()
                .filter_map(|bookmark| bookmark.archive_dir.clone()),
        );

        let mut seen: Vec<PathBuf> = Vec::new();
        for dir in dirs {
            if !seen.contains(&dir) {
                seen.push(dir);
            }
        }
        seen.into_iter().map(ArchiveStore::new).collect()
    }

    /// Take an archive of the focused pane's tree.
    ///
    /// Everything that can be refused is refused *here*, before the note is
    /// asked for: discovering that a tree cannot be archived after typing a
    /// sentence about why you were archiving it is the same mistake
    /// `prepare_edit` avoids by resolving the editor before the screen goes
    /// away.
    fn take_archive(&mut self) {
        if self.planning_in_flight() {
            self.status = "a walk is already out; wait for it or stop it".into();
            return;
        }

        let pane = self.focus;
        let root = self.panes[pane].path().to_path_buf();

        // A ghost is a position in the *other* pane's tree that does not
        // exist here. There is nothing to copy.
        if self.panes[pane].is_ghost() {
            self.status = "this pane is standing in a directory that is not there".into();
            self.status_kind = StatusKind::Problem;
            return;
        }

        // Local only, for now, and said rather than discovered. Archiving a
        // remote tree means downloading all of it -- every time, since the
        // comparison that decides what can be shared has to list the far side
        // first -- and lazysync would be doing it with one status line and no
        // way to resume. The refusal names the way round it, because `sl`
        // followed by this key is the same thing with a reviewable plan in
        // the middle.
        if self.panes[pane].vfs.scheme() != "local" {
            self.status = format!(
                "only local trees can be archived; pull {} first, then archive the copy",
                self.panes[pane].vfs.display_path(&root)
            );
            self.status_kind = StatusKind::Problem;
            return;
        }

        // The store inside the tree would copy every earlier archive into the
        // newest one, and double on every run. Refused rather than filtered:
        // an exclusion the user could override in their own config is not a
        // guard, which is the lesson `safety.backup_dir` taught by being
        // excluded from planning rather than trusted to be listed.
        let store = self.archive_store();
        if store.dir().starts_with(&root) {
            self.status = format!(
                "the archive store is inside this tree ({}); move archive.dir out of it",
                store.dir().display()
            );
            self.status_kind = StatusKind::Problem;
            return;
        }

        if let Err(e) = Filters::parse(&self.config.archive.exclude) {
            self.status = format!("archive.exclude: {e}");
            self.status_kind = StatusKind::Problem;
            return;
        }

        // The archive screen comes up *with* the question, rather than the
        // question being asked over the browser. A note is prose about which
        // copy this is, and the thing that makes it easy to write is the
        // notes already on the list -- see `ui::archives`. It also gives the
        // box the width of the terminal, which a status line could not.
        self.open_archives();
        self.overlay = Overlay::Prompt(Prompt {
            kind: PromptKind::ArchiveNote {
                pane,
                root: root.display().to_string(),
            },
            input: TextInput::new(""),
        });
        self.status.clear();
    }

    /// Start the copy, once the note has been typed.
    ///
    /// `pane` and `root` come from the prompt rather than from the focus,
    /// because the screen changed while the question was open: what is being
    /// archived was decided when the key was pressed, and reading it back off
    /// whatever is focused now would archive something else.
    fn begin_archive(&mut self, pane: usize, root: PathBuf, note: &str) {
        let store = self.archive_store();

        // Rebuilt rather than carried through the prompt, which holds strings
        // and not a compiled matcher. `take_archive` has already refused a
        // pattern that will not parse, so the other arm here is reachable
        // only if the config changed between two keystrokes -- reported
        // rather than unwrapped, since a panic is never the right answer to
        // somebody's config file.
        let Ok(filters) = Filters::parse(&self.config.archive.exclude) else {
            self.status = "archive.exclude could not be parsed".into();
            self.status_kind = StatusKind::Problem;
            return;
        };

        let meta = match store.begin(&root, note, Utc::now()) {
            Ok(meta) => meta,
            Err(e) => {
                self.status = format!("could not start the archive: {e}");
                self.status_kind = StatusKind::Problem;
                return;
            }
        };

        // The previous archive and *when it was taken*: the second half is
        // what stops a file edited within a second of being archived from
        // being shared instead of copied. See `archive::write::unchanged`.
        let base = store
            .newest_complete_for(&root)
            .map(|previous| archive::write::Base {
                tree: store.tree_of(&previous.id),
                taken: previous.created,
            });
        let tree = store.tree_of(&meta.id);
        let dedup = self.config.archive.dedup;
        let read_only = self.config.archive.read_only;
        let label = root.display().to_string();
        let walked_root = root.clone();

        let walk = move |panes: &mut [Box<dyn Vfs>; 2], progress: &mut dyn progress::Progress| {
            let settings = archive::write::Settings {
                base,
                dedup,
                read_only,
                filters: &filters,
            };

            let outcome = archive::write::write(
                panes[pane].as_mut(),
                &walked_root,
                &tree,
                &settings,
                progress,
            )
            .unwrap_or_else(|e| archive::write::Outcome {
                // The root itself could not be read, so the one failure is
                // the whole tree. Carried as an outcome rather than thrown,
                // because the panes have to come back off the thread either
                // way and `finish_archive` is where the remains are cleared.
                failures: vec![archive::write::Failure {
                    path: walked_root.clone(),
                    why: e.to_string(),
                }],
                ..Default::default()
            });

            Walked::Archived(Box::new(outcome))
        };

        // Both panes are lent, though only one is read. The browser is frozen
        // while a walk is out either way -- see `tui`, which accepts nothing
        // but quit and stop -- and handing the walk one pane while leaving
        // the other usable would be offering a browser that cannot be drawn.
        self.start_walk(
            format!("archiving {label}"),
            Planned::Archive {
                meta: Box::new(meta),
            },
            walk,
        );
    }

    /// Flip the archive to complete, or clear away what was stopped.
    fn finish_archive(&mut self, meta: &archive::Meta, outcome: archive::write::Outcome) {
        // The store the copy was begun in, which is not re-derived: the
        // override could have changed if anything had been able to reach the
        // config while the walk was out.
        let store = ArchiveStore::new(meta.store.clone());

        // A stopped copy is debris, not a short archive. The same call
        // `sync::transfer` makes about a partial file: half of something is
        // not a smaller version of it, and offering it as a restore point
        // would invite restoring half a tree over a whole one.
        //
        // A copy that took *nothing* and failed is the same thing arrived at
        // differently -- an unreadable root, a full disk -- and must not be
        // flipped to complete either. An archive of an empty directory is
        // genuinely empty and has no failure to report, which is why the two
        // are told apart by the failures rather than by the count alone.
        let took_nothing = outcome.files == 0 && !outcome.failures.is_empty();
        if outcome.cancelled || took_nothing {
            let removed = store.delete(&meta.id);
            let why = if took_nothing {
                outcome
                    .failures
                    .first()
                    .map_or_else(|| "nothing could be read".to_owned(), |f| f.why.clone())
            } else {
                "stopped".to_owned()
            };

            self.status = match removed {
                Ok(()) => format!("the archive was not taken: {why}"),
                Err(e) => format!(
                    "the archive was not taken ({why}), and {} is still there: {e}",
                    meta.id
                ),
            };
            self.status_kind = if took_nothing {
                StatusKind::Problem
            } else {
                StatusKind::Answer
            };
            return;
        }

        let mut done = meta.clone();
        done.files = outcome.files;
        done.dirs = outcome.dirs;
        done.bytes = outcome.bytes;
        done.linked = outcome.linked;
        done.linked_bytes = outcome.linked_bytes;
        done.symlinks_skipped = outcome.symlinks_skipped;
        done.dedup_unavailable = outcome.dedup_unavailable.clone();
        done.complete = true;

        if let Err(e) = store.write_meta(&done) {
            self.status = format!("the archive was taken but its note could not be written: {e}");
            self.status_kind = StatusKind::Problem;
            return;
        }

        if let Err(e) = audit::append(&audit::Entry::archived(
            Utc::now(),
            &done.root.display().to_string(),
            &store.path_of(&done.id).display().to_string(),
            &outcome,
        )) {
            tracing::warn!("the audit log could not be written: {e}");
        }

        // The path rather than the id. The first thing anybody asks after
        // their first archive is where it went, and this line is where they
        // are looking when they ask it.
        let mut line = format!(
            "archived to {} \u{2014} {} files, {}",
            store.path_of(&done.id).display(),
            done.files,
            crate::ui::format_size(done.unshared_bytes())
        );
        if done.linked > 0 {
            line.push_str(&format!(" ({} shared with the last archive)", done.linked));
        }
        if !outcome.failures.is_empty() {
            line.push_str(&format!(", {} failed", outcome.failures.len()));
        }
        if outcome.symlinks_skipped > 0 {
            line.push_str(&format!(", {} symlinks skipped", outcome.symlinks_skipped));
        }

        // The reason the feature exists is that thirteen copies of one site
        // should not cost thirteen trees, so a run that silently stopped
        // sharing is the one worth saying out loud.
        if let Some(why) = &done.dedup_unavailable {
            line.push_str(&format!(" \u{2014} nothing could be shared: {why}"));
            self.status_kind = StatusKind::Problem;
        } else if outcome.failures.is_empty() {
            self.status_kind = StatusKind::Answer;
        } else {
            self.status_kind = StatusKind::Problem;
        }

        // The question was asked on this screen, so the answer is shown on
        // it: the list is re-read and the new archive is put under the
        // cursor. Being returned to the browser instead would mean taking a
        // copy and seeing nothing of it but a status line.
        //
        // The kind is kept but the line is re-set afterwards, because
        // `open_archives` writes its own count over the status and the thing
        // worth reading here is where this archive went.
        let kind = self.status_kind;
        if matches!(self.screen, Screen::Archives) {
            self.open_archives();
            if let Some(index) = self
                .archives
                .iter()
                .position(|meta| meta.id == done.id && meta.store == done.store)
            {
                self.archive_cursor = index;
            }
        }
        self.status = line;
        self.status_kind = kind;
    }

    /// The archive a plan is restoring from, if it is restoring from one.
    ///
    /// Derived from where the files are coming *from*: a source root inside
    /// the store is an archive, and the directory immediately under the store
    /// is its id. Nothing is remembered, so nothing can be remembered wrongly
    /// -- including after a plan that was built and then cancelled.
    fn restored_archive(&self, plan: &Plan) -> Option<String> {
        self.archive_stores().into_iter().find_map(|store| {
            plan.source_root
                .strip_prefix(store.dir())
                .ok()?
                .components()
                .next()
                .map(|id| id.as_os_str().to_string_lossy().into_owned())
        })
    }

    /// Open the archive list.
    fn open_archives(&mut self) {
        // Read fresh, like the audit log: another lazysync, or a deletion
        // done by hand in a file manager, both change these directories while
        // the screen is not looking at them.
        self.archives = self
            .archive_stores()
            .iter()
            .flat_map(ArchiveStore::list)
            .collect();
        // One list across several stores, so the ordering has to be redone:
        // each store sorted its own, and newest-first is a property of what
        // is on screen rather than of any one directory.
        self.archives
            .sort_by(|a, b| b.created.cmp(&a.created).then_with(|| a.id.cmp(&b.id)));
        self.archive_cursor = 0;
        self.screen = Screen::Archives;
        self.status = if self.archives.is_empty() {
            "no archives yet".into()
        } else {
            let bytes: u64 = self
                .archives
                .iter()
                .map(archive::Meta::unshared_bytes)
                .sum();
            format!(
                "{} archive(s), {} on disk",
                self.archives.len(),
                crate::ui::format_size(bytes)
            )
        };
    }

    pub fn selected_archive(&self) -> Option<&archive::Meta> {
        self.archives.get(self.archive_cursor)
    }

    /// The archive list's keys.
    fn handle_archives(&mut self, action: Action) {
        let last = self.archives.len().saturating_sub(1);
        match action {
            Action::MoveDown => self.archive_cursor = (self.archive_cursor + 1).min(last),
            Action::MoveUp => self.archive_cursor = self.archive_cursor.saturating_sub(1),
            Action::MoveTop => self.archive_cursor = 0,
            Action::MoveBottom => self.archive_cursor = last,
            Action::HalfPageDown | Action::PageDown => {
                self.archive_cursor = (self.archive_cursor + 10).min(last);
            }
            Action::HalfPageUp | Action::PageUp => {
                self.archive_cursor = self.archive_cursor.saturating_sub(10);
            }

            Action::RestoreArchive => self.restore_archive(false),
            Action::RestoreArchiveExactly => self.restore_archive(true),

            Action::EditNote => match self.selected_archive() {
                Some(meta) => {
                    self.overlay = Overlay::Prompt(Prompt {
                        kind: PromptKind::EditArchiveNote {
                            store: meta.store.clone(),
                            id: meta.id.clone(),
                        },
                        input: TextInput::new(meta.note.clone()),
                    });
                }
                None => self.status = "nothing to annotate".into(),
            },

            // A question rather than a plan, and the one place in this
            // feature that is not plan-then-confirm. A plan earns its keep by
            // showing a comparison per row and letting rows be excluded;
            // removing one named thing in full has neither, and twenty
            // thousand delete rows nobody reads is a worse review than a
            // sentence that names the archive, its note and its size.
            Action::DeleteArchive => match self.selected_archive() {
                Some(meta) => {
                    let note = if meta.note.trim().is_empty() {
                        "no note".to_string()
                    } else {
                        format!("{:?}", meta.note)
                    };
                    self.overlay = Overlay::Question(Question::new(
                        format!(
                            "Delete the archive {} ({note}, {} files, {})? The copy and the note \
                             go together, and neither can be undone.",
                            meta.id,
                            meta.files,
                            crate::ui::format_size(meta.unshared_bytes())
                        ),
                        Pending::DeleteArchive {
                            store: meta.store.clone(),
                            id: meta.id.clone(),
                        },
                        Pending::Nothing,
                    ));
                }
                None => self.status = "nothing to delete".into(),
            },

            Action::Refresh => self.open_archives(),
            Action::Help => self.overlay = Overlay::Help { scroll: 0 },
            Action::Cancel => {
                self.screen = Screen::Browser;
                self.status.clear();
            }
            Action::Quit => self.should_quit = true,
            _ => {}
        }
    }

    /// Correct an archive's note.
    ///
    /// The store is passed in rather than looked up from the id, because an
    /// id is unique only within a store -- `Store::unique_id` can only see
    /// its own directory. Two connections archiving one tree in the same
    /// second into two stores produce the same name twice, and a lookup by
    /// id alone would then act on whichever came first in the list.
    fn set_archive_note(&mut self, store: &Path, id: &str, note: &str) {
        match ArchiveStore::new(store.to_path_buf()).set_note(id, note) {
            Ok(()) => {
                // Re-read rather than patched in place: the list is a copy of
                // what is on disk, and the one on disk is what a restore will
                // read.
                let cursor = self.archive_cursor;
                self.open_archives();
                self.archive_cursor = cursor.min(self.archives.len().saturating_sub(1));
                self.status = format!("noted: {id}");
                self.status_kind = StatusKind::Answer;
            }
            Err(e) => {
                self.status = format!("the note could not be written: {e}");
                self.status_kind = StatusKind::Problem;
            }
        }
    }

    /// Delete an archive, once the dialog has been answered.
    fn delete_archive(&mut self, store: &Path, id: &str) {
        let store = ArchiveStore::new(store.to_path_buf());

        // Read before the removal, because the entry is what the log records
        // and in a moment there will be nothing to read it from.
        let meta = store.read_meta(id).ok();

        match store.delete(id) {
            Ok(()) => {
                if let Some(meta) = &meta {
                    if let Err(e) = audit::append(&audit::Entry::archive_deleted(Utc::now(), meta))
                    {
                        tracing::warn!("the audit log could not be written: {e}");
                    }
                }
                let cursor = self.archive_cursor;
                self.open_archives();
                self.archive_cursor = cursor.min(self.archives.len().saturating_sub(1));
                self.status = format!("deleted {id}");
                self.status_kind = StatusKind::Answer;
            }
            Err(e) => {
                self.status = format!("could not delete {id}: {e}");
                self.status_kind = StatusKind::Problem;
            }
        }
    }

    /// Plan putting an archive back.
    ///
    /// **The archive is opened in the other pane**, and the restore is then an
    /// ordinary local-to-local plan between two panes. That is not a
    /// presentation trick: `Transfer::step` takes both panes and each row's
    /// `target_pane` decides which side it writes to, so the roots a restore
    /// is applied against are the *panes'* roots. A plan whose source was a
    /// directory no pane held would have been reviewed against the archive
    /// and applied against whatever the pane happened to be showing -- which
    /// is the class of bug that reported success while writing to the wrong
    /// side twice in phase 6.
    ///
    /// So: the left pane goes to the tree the archive recorded, the right
    /// pane becomes the archive, and the plan is a pull. `exact` is the only
    /// difference between the two restores -- one flag, not a second path --
    /// and it is what turns the plan into one that deletes whatever the
    /// archive does not have.
    fn restore_archive(&mut self, exact: bool) {
        let Some(meta) = self.selected_archive().cloned() else {
            self.status = "nothing to restore".into();
            return;
        };

        if !meta.complete {
            self.status = format!(
                "{} was never finished; there is no whole tree in it to put back",
                meta.id
            );
            self.status_kind = StatusKind::Problem;
            return;
        }

        // A live session in the pane the archive needs. Refused rather than
        // closed on the user's behalf: closing a connection is a decision,
        // and it already has its own question.
        if self.panes[1].vfs.has_session() {
            self.status = match self.keys_for(&[Action::ShowConnections]) {
                Some(key) => format!(
                    "a restore opens the archive in the right-hand pane; close the connection \
                     first ({key})"
                ),
                None => "a restore opens the archive in the right-hand pane; close the \
                         connection first"
                    .into(),
            };
            self.status_kind = StatusKind::Problem;
            return;
        }

        // The root the archive recorded, not wherever the panes are. A
        // restore that landed in whatever directory you were browsing is a
        // footgun with a plan in front of it, and a plan is not a defence
        // against being pointed at the wrong tree.
        if !meta.root.is_dir() {
            self.status = format!(
                "{} is not there any more; create it before restoring {}",
                meta.root.display(),
                meta.id
            );
            self.status_kind = StatusKind::Problem;
            return;
        }

        let tree = ArchiveStore::new(meta.store.clone()).tree_of(&meta.id);
        self.panes[0].replace_vfs(Box::new(LocalFs::new()));
        self.panes[0].navigate_to(meta.root.clone());
        self.panes[1].replace_vfs(Box::new(LocalFs::new()));
        self.panes[1].navigate_to(tree);
        self.sync_browse = false;
        self.desynced = false;
        self.focus = 0;
        self.screen = Screen::Browser;

        let mode = if exact {
            SyncMode::MirrorPull
        } else {
            SyncMode::Pull
        };
        self.begin_sync(mode);
    }

    /// Turn watch mode on or off for the local pane's tree.
    fn toggle_watch(&mut self) {
        if self.watcher.is_some() {
            self.watcher = None;
            self.status = "watching stopped".into();
            return;
        }

        // No profile and a profile that says `watch = "off"` are different
        // situations with different fixes, and saying "this profile" when
        // there is no profile sends somebody looking for a setting they have
        // not written yet.
        let Some(name) = self.active_profile.clone() else {
            self.status = "watching needs a sync profile on this connection; set one in its \
                           editor, with watch = \"batch\" or \"auto\""
                .into();
            return;
        };

        let mode = self.watch_mode();
        if matches!(mode, Watch::Off) {
            // A profile that does not ask to be watched is not watched by a
            // keystroke either: `watch` is where the behaviour is declared,
            // and `auto` in particular applies without confirming.
            self.status = format!(
                "[profiles.{name}] has watch = \"off\"; set \"batch\" or \"auto\" to use it"
            );
            return;
        }

        let root = self.panes[0].path().to_path_buf();
        match watch::Watcher::start(&root, self.watch_debounce()) {
            Ok(watcher) => {
                self.watcher = Some(watcher);
                self.status = format!(
                    "watching {} -- changes {} after {}ms of quiet",
                    root.display(),
                    match mode {
                        Watch::Auto => "sync automatically",
                        _ => "open a plan",
                    },
                    self.watch_debounce().as_millis()
                );
            }
            Err(e) => self.status = e,
        }
    }

    /// Whether this connection has a sync profile that exists in config.
    ///
    /// The two profile-driven commands are the only ones in the browser whose
    /// availability depends on the *connection* rather than on what is bound,
    /// so the key bar asks before advertising them -- a hint for a key that
    /// can only produce an error message is worse than no hint.
    pub fn profile_available(&self) -> bool {
        self.active_profile
            .as_ref()
            .is_some_and(|name| self.config.profiles.contains_key(name))
    }

    /// Whether watching would start, or is already running.
    pub fn watch_available(&self) -> bool {
        self.watcher.is_some() || !matches!(self.watch_mode(), Watch::Off)
    }

    /// What the active profile says about watching.
    fn watch_mode(&self) -> Watch {
        self.active_profile
            .as_ref()
            .and_then(|name| self.config.profiles.get(name))
            .map_or(Watch::Off, |profile| profile.watch)
    }

    fn watch_debounce(&self) -> std::time::Duration {
        let ms = self
            .active_profile
            .as_ref()
            .and_then(|name| self.config.profiles.get(name))
            .map_or(2000, |profile| profile.debounce_ms);
        std::time::Duration::from_millis(ms)
    }

    /// How long the main loop may block before a watcher needs attention.
    ///
    /// The soonest of the sync watcher's and the panes', because a deadline
    /// that is not the shortest one is a wake-up that arrives late.
    pub fn watch_deadline(&self) -> Option<std::time::Duration> {
        let sync = self
            .watcher
            .as_ref()
            .and_then(watch::Watcher::next_deadline);

        self.local_watch
            .iter()
            .flatten()
            .filter_map(watch::Watcher::next_deadline)
            .chain(sync)
            .min()
    }

    /// How long a pane's listing may be out of date.
    ///
    /// Short, because this is a redraw of rows already on screen rather than
    /// a sync: an editor writing a file produces a handful of events over a
    /// few milliseconds, and a quarter of a second collects them without the
    /// row visibly lagging the save.
    const BROWSER_DEBOUNCE: Duration = Duration::from_millis(250);

    /// Keep a watch on each local pane's directory, following them as they
    /// navigate.
    ///
    /// Re-armed rather than moved, because `notify` has no "watch this
    /// instead" -- and dropping the old watcher is what stops events from the
    /// directory the pane has left.
    fn arm_local_watches(&mut self) {
        for index in 0..self.panes.len() {
            // A remote pane cannot be watched, and a ghost is standing on a
            // directory that does not exist to watch.
            let watchable = !self.panes[index].vfs.has_session() && !self.panes[index].is_ghost();
            if !watchable {
                self.local_watch[index] = None;
                continue;
            }

            let here = self.panes[index].path().to_path_buf();
            if self.local_watch[index]
                .as_ref()
                .is_some_and(|watcher| watcher.root() == here)
            {
                continue;
            }

            // A failure is not worth a message. The listing is still correct
            // when it is read, the refresh key still works, and a pane that
            // announced "could not watch this directory" on every navigation
            // would be noise about something nobody asked for.
            self.local_watch[index] =
                match watch::Watcher::start_shallow(&here, Self::BROWSER_DEBOUNCE) {
                    Ok(watcher) => Some(watcher),
                    Err(e) => {
                        tracing::debug!("not watching {}: {e}", here.display());
                        None
                    }
                };
        }
    }

    /// Re-read any local pane whose directory has changed underneath it.
    ///
    /// Called once per pass of the loop, before the draw. The reload goes
    /// through the ordinary request, so it keeps the cursor on the entry it
    /// was on and costs nothing when nothing has changed.
    pub fn refresh_changed_panes(&mut self) {
        // Not while a transfer or a plan is running. Both are busy with these
        // backends, and a transfer writing into the watched directory would
        // otherwise have the browser re-listing after every file.
        if self.transfer_is_active() || self.planning_in_flight() {
            return;
        }

        self.arm_local_watches();

        for index in 0..self.panes.len() {
            let Some(watcher) = &mut self.local_watch[index] else {
                continue;
            };
            if !watcher.poll() {
                continue;
            }

            // Taken, not read: the batch has done its job by existing, and
            // leaving it would re-arm the deadline for ever.
            let changed = watcher.take().len();
            tracing::debug!("pane {index}: {changed} change(s) on disk, re-listing");
            self.panes[index].request_reload();
        }
    }

    /// Give the watcher a chance to notice changes, and act on a ready batch.
    ///
    /// Called once per frame. Does nothing unless a batch has gone quiet for
    /// the debounce window.
    pub fn step_watch(&mut self) {
        // Not while something else is already in front: opening a plan over a
        // plan, or over a transfer, would take the screen out from under a
        // decision the user is in the middle of making. Nor while a walk is
        // already out -- both panes' backends are with it.
        if !matches!(self.screen, Screen::Browser)
            || self.transfer.is_some()
            || self.planning_in_flight()
        {
            return;
        }

        let Some(watcher) = &mut self.watcher else {
            return;
        };
        if !watcher.poll() {
            return;
        }

        let batch = watcher.take();
        let count = batch.len();

        // The batch decides *when* to sync, not what. The planner walks the
        // trees as it always does -- syncing only the paths that fired events
        // would miss whatever the watcher dropped (inotify queues overflow)
        // and would make watch mode disagree with what `sp` does on the same
        // trees.
        let profile_mode = self
            .active_profile
            .as_ref()
            .and_then(|name| self.config.profiles.get(name))
            .map_or(SyncMode::Push, |profile| profile.mode);

        // Over a remote this returns with the walk still running, and
        // `finish_watched` is called when it lands. Over two local panes it
        // has already been called by the time this does.
        self.begin_sync_unattended(profile_mode, count);
    }

    /// What watch mode does with a plan nobody asked to see.
    fn finish_watched(&mut self, plan: Plan, mode: SyncMode, changes: usize) {
        // A walk that stopped itself or was stopped says so and does nothing
        // else. Auto-applying half a plan is the one outcome worse than not
        // syncing.
        if plan.aborted.is_some() || plan.cancelled {
            self.status = format!("{changes} change(s): the {} did not finish", mode.label());
            self.status_kind = StatusKind::Problem;
            return;
        }

        // Nothing to do after all: the change was to something excluded, or
        // it was already in agreement.
        //
        // An empty plan is dropped rather than shown. A scoped plan with
        // nothing in it but identical rows *opens* the window, so a row the
        // comparison was too weak to call changed can be forced across --
        // right when somebody marked a file and pressed a key, and wrong
        // here, where nobody pressed anything and marks left over in a pane
        // are enough to scope the plan. A window appearing over the browser
        // on its own, let alone an empty plan being auto-applied, is not what
        // watch mode is for.
        if plan.is_empty() {
            self.status = format!("{changes} change(s) seen, nothing to sync");
            self.status_kind = StatusKind::Note;
            return;
        }

        if plan.refusal.is_some() {
            // The safety rails apply in watch mode exactly as they do by
            // hand, and a refusal is the one thing that must never be
            // auto-applied. Shown, so the refusal can be read.
            self.open_plan(plan, mode);
            return;
        }

        let watch = self.watch_mode();
        self.open_plan(plan, mode);

        match watch {
            Watch::Auto => {
                self.status = format!("{changes} change(s): syncing");
                self.status_kind = StatusKind::Note;
                // Nobody saw this plan, which is exactly what the log needs
                // to record: an unattended sync is a different event from a
                // reviewed one.
                self.transfer_confirmed = false;
                self.apply_plan();
            }
            // Batch and Off both leave the plan on screen. `Off` cannot reach
            // here, since the watcher would not have started.
            _ => {
                self.status = format!("{changes} change(s) since the last sync -- review and y");
                self.status_kind = StatusKind::Note;
            }
        }
    }

    /// Put a plan on screen, with the window's folding set up for it.
    fn open_plan(&mut self, plan: Plan, mode: SyncMode) {
        self.plan_mode = mode;
        self.plan_cursor = 0;
        self.folded = if self.config.confirm.fold_skipped && plan.scoped_to.is_none() {
            vec![Section::Skipped]
        } else {
            Vec::new()
        };
        self.plan = Some(plan);
        self.screen = Screen::Confirm;
    }

    /// Which executor the active profile asks for.
    fn active_executor(&self) -> Executor {
        self.active_profile
            .as_ref()
            .and_then(|name| self.config.profiles.get(name))
            .map_or(Executor::Auto, |profile| profile.executor)
    }

    /// How each pane's current directory looks to an external tool.
    fn external_endpoints(&self) -> delegate::Endpoints {
        delegate::Endpoints {
            local: self.panes[0].vfs.external_spec(self.panes[0].path()),
            remote: self.panes[1].vfs.external_spec(self.panes[1].path()),
        }
    }

    /// Do a slice of the transfer in flight. Called once per frame.
    pub fn step_transfer(&mut self) {
        let Some(transfer) = &mut self.transfer else {
            return;
        };
        if transfer.is_finished() {
            return;
        }

        // Handed over as panes, in pane order, rather than sorted into a
        // source and a destination: each row names the side it writes to, so
        // a bisync plan moving files both ways works through the same call.
        // The mode's direction is deliberately not consulted here any more --
        // it is already baked into every row's `target_pane`, and reading it
        // again would be a second source of truth about which way files go.
        let local_root = self.panes[0].path().to_path_buf();
        let remote_root = self.panes[1].path().to_path_buf();

        let (first, second) = self.panes.split_at_mut(1);

        let finished = transfer.step(
            first[0].vfs.as_mut(),
            &local_root,
            second[0].vfs.as_mut(),
            &remote_root,
        );

        if finished {
            self.finish_transfer();
        }
    }

    fn finish_transfer(&mut self) {
        let Some(transfer) = &self.transfer else {
            return;
        };

        for failure in transfer.report().failures() {
            tracing::warn!("{}: {:?}", failure.path.display(), failure.outcome);
        }
        self.status = transfer.report().summary();
        self.last_report = Some(transfer.report().clone());

        // Both panes get re-read: the destination obviously changed, and on a
        // local-to-local sync the source directory may have had a partial
        // file written next to it.
        for pane in &mut self.panes {
            pane.request_reload();
        }

        // Record what a bisync achieved, so the next run can tell a creation
        // from a deletion. Done after the panes reload, because the snapshot
        // re-stats what actually landed.
        //
        // The plan comes back off the *queue*, not from `self.plan`: applying
        // moves it into the queue, so reading `self.plan` here found nothing
        // and the snapshot was silently never written -- which made every
        // bisync a first run for ever, and deletions never propagate.
        let plan = self.transfer.as_ref().map(|t| t.plan().clone());
        if let (Some((local_root, remote_key)), Some(plan)) =
            (self.bisync_snapshot.clone(), plan.clone())
        {
            self.store_snapshot(&local_root, &remote_key, &plan);
            self.bisync_snapshot = None;
        }

        self.record_run(plan.as_ref());
    }

    /// Put the finished run in the audit log.
    ///
    /// Best effort by design: the sync has already happened, so refusing to
    /// acknowledge it because the record could not be written would be the
    /// wrong way round. A failure goes in the status line and nowhere else.
    fn record_run(&mut self, plan: Option<&Plan>) {
        let Some(report) = self.last_report.clone() else {
            return;
        };
        let Some(plan) = plan else { return };

        // A restore is a pull in every mechanical sense, and filing it as one
        // would lose the only fact the log is being asked for: which archive
        // the tree came back from.
        //
        // Read off the plan rather than remembered in a field. A field set
        // when the restore was planned would still be set after a plan the
        // user cancelled, and the next ordinary pull would be filed as a
        // restore from an archive it never touched. The plan's own source
        // root cannot go stale: it *is* where the files came from.
        let mode = match self.restored_archive(plan) {
            Some(id) => format!("restore from {id}"),
            None => self.plan_mode.label().to_owned(),
        };

        let entry = audit::Entry::from_report(
            chrono::Utc::now(),
            &mode,
            self.transfer_engine,
            &plan.source_root.display().to_string(),
            &plan.dest_root.display().to_string(),
            self.transfer_confirmed,
            &report,
        )
        .overriding(plan.overrides());

        if let Err(e) = audit::append(&entry) {
            tracing::warn!("the audit log could not be written: {e}");
        }

        // Back to the default for the next run, which is reviewed unless
        // something says otherwise.
        self.transfer_confirmed = true;
    }

    /// Whether the main loop should keep stepping rather than blocking on
    /// input.
    pub fn transfer_is_active(&self) -> bool {
        self.transfer
            .as_ref()
            .is_some_and(|t| !t.is_finished() && t.state() != TransferState::Paused)
    }

    // ── Listings ─────────────────────────────────────────────────────────

    /// Start any listing that has been asked for.
    ///
    /// Called from the main loop between keystrokes, which is the one place
    /// where no operation is part-way through: a pane with a session lends
    /// its backend to a worker thread here, and until it is back the pane
    /// cannot do anything else. See `browser::pane`.
    pub fn begin_listings(&mut self) {
        // Never while a transfer is running. The queue is stepping through
        // these same backends a chunk per frame, and lending one out from
        // under it would fail the transfer rather than delay it. The request
        // keeps until the transfer is done, which is when the panes wanted
        // re-reading anyway.
        //
        // Nor while a plan is being walked, and there the reason is sharper:
        // the backends are already lent out. A reload started now would hand
        // a worker thread the `Parked` stand-in, list nothing through it, and
        // then be overwritten when the walk puts the real one back.
        if self.transfer_is_active() || self.planning_in_flight() {
            return;
        }

        for pane in &mut self.panes {
            pane.begin_reload();
        }
    }

    /// Whether a pane's backend is out on a worker thread.
    pub fn listing_in_flight(&self) -> bool {
        self.panes.iter().any(Pane::is_listing)
    }

    /// Take back whatever has come home. `true` once every pane is whole.
    pub fn collect_listings(&mut self) -> bool {
        let mut whole = true;
        for pane in &mut self.panes {
            // `&=` rather than `&&`, which short circuits: every pane has to
            // be polled on every pass, and stopping at the first one still
            // out would leave the other's answer sitting in its channel.
            whole &= pane.collect_reload();
        }
        whole
    }

    /// What to say while a listing is out.
    ///
    /// The elapsed time only appears once there is some: a listing that
    /// answers in 80ms should not flash a stopwatch, and one that has been
    /// going for half a minute should say so rather than look stuck.
    pub fn listing_status(&self) -> Option<String> {
        let (path, elapsed) = self.panes.iter().find_map(Pane::listing_progress)?;

        let waited = elapsed.as_secs();
        Some(if waited == 0 {
            format!("listing {}...", path.display())
        } else {
            format!("listing {}... {waited}s", path.display())
        })
    }

    /// Dismiss the finished transfer's report, if that is what is on screen.
    ///
    /// `true` when the keystroke was spent doing it. Called with the *raw*
    /// key, before the keymap gets a look, because the screen says "any key
    /// to return to the browser" and has to mean it. Routed through the
    /// keymap it meant "any key bound in queue mode", which is why `esc`
    /// worked and `space` and `enter` did nothing at all -- a dead screen
    /// with no way out that the text on it would tell you about.
    pub fn dismiss_finished_transfer(&mut self) -> bool {
        if self.mode() != Mode::Queue {
            return false;
        }

        // No transfer with the queue on screen is a state that should not
        // happen; returning to the browser is the way out of it either way.
        if self.transfer.as_ref().is_some_and(|t| !t.is_finished()) {
            return false;
        }

        self.transfer = None;
        self.screen = Screen::Browser;
        true
    }

    /// The progress screen's keys.
    fn handle_queue(&mut self, action: Action) {
        // Also reached by a bound key -- `esc`, `p`, a motion -- arriving on
        // a report that is already finished.
        if self.dismiss_finished_transfer() {
            return;
        }

        let Some(transfer) = &mut self.transfer else {
            self.screen = Screen::Browser;
            return;
        };

        match action {
            Action::TogglePause => transfer.toggle_pause(),
            Action::Cancel => transfer.cancel(),
            Action::Help => self.overlay = Overlay::Help { scroll: 0 },
            _ => {}
        }
    }

    /// The yes/no dialog.
    ///
    /// Three ways to answer, which is deliberate: the selection plus Submit
    /// for somebody reading the buttons, and a direct key per answer for
    /// somebody who already knows what they are confirming. What none of them
    /// is, is a bare Enter meaning yes -- the selection starts on "no", so the
    /// reflex keystroke declines.
    fn handle_question(&mut self, action: Action) {
        let Overlay::Question(question) = &mut self.overlay else {
            return;
        };

        let pending = match action {
            // Two buttons, so either direction is the same move.
            Action::NextChoice | Action::PrevChoice => {
                question.answer = question.answer.other();
                return;
            }
            Action::Submit => match question.answer {
                Answer::Yes => question.on_yes.clone(),
                Answer::No => question.on_no.clone(),
            },
            Action::Apply => question.on_yes.clone(),
            Action::Cancel => question.on_no.clone(),
            _ => return,
        };

        self.overlay = Overlay::None;
        self.run_pending(pending);
    }

    fn run_pending(&mut self, pending: Pending) {
        match pending {
            Pending::CreateDir { pane, path } => match self.panes[pane].create_dir(&path) {
                Ok(()) => {
                    self.panes[pane].navigate_to(path.clone());
                    self.status = format!("created {}", path.display());
                }
                Err(e) => {
                    // A failed mkdir ghosts rather than stranding the pane, so
                    // backing out still re-couples.
                    self.panes[pane].ghost_at(path);
                    self.status = format!("could not create it: {e}");
                }
            },
            Pending::GhostAt { pane, path } => {
                self.panes[pane].ghost_at(path.clone());
                self.status = format!("{} does not exist on the other side", path.display());
            }

            Pending::DeleteArchive { store, id } => self.delete_archive(&store, &id),
            Pending::DeleteBookmark { name } => {
                self.store.remove(&name);
                // Take the stored password with it, so deleting a connection
                // does not leave its secret orphaned in the keyring.
                if let Err(e) = secrets::forget(&name) {
                    tracing::debug!("could not forget the password for {name}: {e}");
                }
                match self.store.save_default() {
                    Ok(()) => self.status = format!("deleted {name}"),
                    Err(e) => self.status = format!("could not save: {e}"),
                }
                self.clamp_bookmark_cursor();
            }

            Pending::TrustHostKey => {
                let (Some(key), Some(bookmark)) = (self.host_key.take(), self.connecting.clone())
                else {
                    self.status = "nothing left to trust".into();
                    return;
                };

                match ssh::trust(&key) {
                    Ok(path) => {
                        tracing::info!("recorded a host key in {}", path.display());
                        self.collect_secret_and_open(&bookmark);
                    }
                    Err(e) => {
                        // Not fatal to the connection, only to remembering it:
                        // refusing to continue would be stricter than ssh
                        // itself, which connects and warns.
                        self.status = format!("could not record the host key: {e}");
                        self.collect_secret_and_open(&bookmark);
                    }
                }
            }

            Pending::ForgetPassword { name } => {
                if let Err(e) = secrets::forget(&name) {
                    // The reopen is still worth doing: the entry may already
                    // be gone, and either way the prompt is what the user
                    // asked for.
                    tracing::debug!("could not forget the password for {name}: {e}");
                }

                match self.store.get(&name).cloned() {
                    Some(bookmark) => {
                        self.status = format!("forgot the saved password for {name}");
                        // Straight to the secret step, not `begin_open`: the
                        // host key was already checked on the attempt that
                        // just failed, and asking about it again would be a
                        // second dialog for a question already answered.
                        self.collect_secret_and_open(&bookmark);
                    }
                    None => self.status = format!("{name} is no longer in the list"),
                }
            }

            Pending::ApplyPlan => self.apply_plan(),

            Pending::LeaveConnection => self.close_connection(),

            Pending::DeleteEntries { pane, names } => self.delete_entries(pane, &names),

            Pending::OverrideProtect { path } => self.override_protect(&path),

            Pending::Nothing => {
                self.connecting = None;
                self.host_key = None;
                // Declining the delete confirmation returns to the window
                // rather than discarding the plan: the user may want to
                // exclude the deletions and apply the rest.
                if !matches!(self.screen, Screen::Confirm) {
                    self.status.clear();
                }
            }
        }
    }

    // ── Movement helpers ─────────────────────────────────────────────────

    fn move_cursor(&mut self, delta: isize) {
        if self.union_view {
            let count = self.row_count();
            if count == 0 {
                self.union_cursor = 0;
                return;
            }
            self.union_cursor = self
                .union_cursor
                .saturating_add_signed(delta)
                .min(count - 1);
        } else {
            self.focused_mut().move_cursor(delta);
            self.after_cursor_moved(self.focus);
        }
    }

    fn cursor_to(&mut self, index: usize) {
        if self.union_view {
            self.union_cursor = index.min(self.row_count().saturating_sub(1));
        } else if index == 0 {
            self.focused_mut().cursor_to_top();
            self.after_cursor_moved(self.focus);
        } else {
            self.focused_mut().cursor_to_bottom();
            self.after_cursor_moved(self.focus);
        }
    }

    /// Keep the other pane on the same row after the leader's cursor moved.
    ///
    /// The within-a-directory counterpart of [`Self::after_leader_moved`],
    /// and it answers the same two questions the same way: only the leader
    /// propagates, and who leads is the configured policy applied to which
    /// pane has *focus*.
    ///
    /// Focus rather than `moved` specifically for the wheel, which scrolls
    /// whatever is under the pointer without taking focus. Reading the other
    /// pane with the mouse is a deliberate look at the other side, and it
    /// must not drag the pane you are working in along behind it.
    ///
    /// Union view is excluded because it has no second cursor to move: both
    /// panes already render one merged list from `union_cursor`.
    fn after_cursor_moved(&mut self, moved: usize) {
        if !self.sync_browse || self.union_view {
            return;
        }

        let leader =
            sync_browse::leader_side(self.config.sync_browse.leader, Side::from_index(self.focus))
                .index();

        if moved != leader {
            return;
        }

        let (first, second) = self.panes.split_at_mut(1);
        if leader == 0 {
            sync_browse::follow_cursor(&first[0], &mut second[0]);
        } else {
            sync_browse::follow_cursor(&second[0], &mut first[0]);
        }
    }

    // ── Navigation helpers ───────────────────────────────────────────────

    /// Enter the selected directory, carrying the other pane along when
    /// synchronized browsing is on.
    fn enter(&mut self) {
        if self.union_view {
            self.enter_union_row();
            return;
        }

        if self.focused_mut().enter_selected().is_none() {
            // A file, not a directory. Enter on one syncs it, if the
            // connection says what with.
            if self.focused().selected().is_some() {
                self.sync_selected();
            }
            return;
        }

        self.after_leader_moved();
    }

    /// What Enter on a file does: sync it with the connection's default mode.
    ///
    /// **Marked files win over the row under the cursor.** Marking three
    /// things and pressing Enter has to mean those three, or marks would be
    /// a selection that the most obvious key ignores. With nothing marked,
    /// the scope is the single row you are on.
    ///
    /// The scope is a top-level name within the directory on screen, which
    /// is the same shape `sp` already narrows by -- so this adds a key, not
    /// a second way for a plan to be narrowed.
    fn sync_selected(&mut self) {
        let Some(mode) = self.default_sync_mode() else {
            self.status = "this connection has no default sync; set `Enter syncs` in its \
                           editor"
                .into();
            self.status_kind = StatusKind::Problem;
            return;
        };

        // A two-way sync cannot be narrowed, and the dangerous reading of
        // that is to run it unnarrowed: press Enter on one file, sync the
        // entire tree both ways. Refused instead, and the message names the
        // key that does mean "the whole tree".
        if !mode.can_be_scoped() {
            let whole_tree = self
                .keys_for(&[Action::SyncBisync])
                .map(|keys| format!("; {keys} syncs the whole tree"))
                .unwrap_or_default();
            self.status = format!("a two-way sync cannot be narrowed to a selection{whole_tree}");
            self.status_kind = StatusKind::Problem;
            return;
        }

        let marks = self.focused().marks().clone();
        let scope = if marks.is_empty() {
            let Some(entry) = self.focused().selected() else {
                return;
            };
            HashSet::from([entry.name.clone()])
        } else {
            marks
        };

        self.begin_sync_scoped(mode, Some(scope));
    }

    // ── Keeping a session alive ──────────────────────────────────────────

    /// How long until the next keepalive ping, for the event loop's wait.
    ///
    /// `None` when there is nothing to keep alive -- no session-backed pane,
    /// or `keepalive_secs = 0`. That is what stops a two-local-pane lazysync
    /// waking up once a minute for no reason.
    ///
    /// It is deliberately *not* suppressed during a transfer: a sync is a
    /// stream of real operations, so the session cannot be idle, and the
    /// elapsed check below makes the ping a no-op anyway.
    pub fn keepalive_deadline(&self) -> Option<Duration> {
        let every = self.config.connection.keepalive()?;
        let last = self.keepalive_at?;
        if !self.panes.iter().any(|pane| pane.vfs.has_session()) {
            return None;
        }
        Some(every.saturating_sub(last.elapsed()))
    }

    /// Ping the session if it is time, and reconnect if the ping says it is
    /// gone.
    ///
    /// Called from the event loop on every pass, like `poll_watcher`, rather
    /// than only when the deadline fires -- so a wake-up for some other
    /// reason also satisfies the schedule and the two clocks cannot drift
    /// into pinging twice in a row.
    pub fn tick_keepalive(&mut self) {
        // Not while a walk has the backends. A ping through a `Parked`
        // stand-in fails by design, and failing a keepalive is how a
        // reconnect gets started -- so this would tear down and rebuild a
        // session that is busy being used, out on another thread.
        if self.planning_in_flight() {
            return;
        }

        let Some(every) = self.config.connection.keepalive() else {
            return;
        };
        let Some(last) = self.keepalive_at else {
            return;
        };
        if last.elapsed() < every {
            return;
        }

        self.keepalive_at = Some(Instant::now());

        let Some(index) = self.panes.iter().position(|pane| pane.vfs.has_session()) else {
            return;
        };

        let path = self.panes[index].path().to_path_buf();
        match self.panes[index].vfs.keepalive(&path) {
            Ok(()) => tracing::trace!("keepalive ok on pane {index}"),
            Err(e) => {
                tracing::info!("keepalive failed on pane {index}: {e}");
                self.handle_lost_connection(index, &e.to_string());
            }
        }
    }

    /// Make sure every session-backed pane still has a live one.
    ///
    /// Pings each, and reconnects the ones that do not answer. Shares the
    /// keepalive's machinery deliberately: there is one idea of what "the
    /// connection is gone" means and one way of putting it back, and a second
    /// one here would drift from it.
    ///
    /// The ping's own cost is why this is not done on every keystroke -- it
    /// is a round trip -- and why it is done here, where the alternative is
    /// discovering the answer half way through writing files.
    fn refresh_sessions(&mut self) {
        for index in 0..self.panes.len() {
            if !self.panes[index].vfs.has_session() {
                continue;
            }

            let path = self.panes[index].path().to_path_buf();
            if let Err(e) = self.panes[index].vfs.keepalive(&path) {
                tracing::info!("pane {index} is not answering before a transfer: {e}");
                self.handle_lost_connection(index, &e.to_string());
            }
        }

        self.keepalive_at = Some(Instant::now());
    }

    /// The session is gone: put it back, or say so.
    fn handle_lost_connection(&mut self, pane: usize, why: &str) {
        if !self.config.connection.auto_reconnect {
            self.status = format!("the connection dropped ({why})");
            self.status_kind = StatusKind::Problem;
            return;
        }

        match self.reconnect(pane) {
            Ok(name) => {
                self.status = format!("reconnected to {name}");
                self.status_kind = StatusKind::Answer;
            }
            Err(e) => {
                self.status = e;
                self.status_kind = StatusKind::Problem;
            }
        }
    }

    /// Re-open the dropped connection into `pane`, keeping where you were.
    ///
    /// **The credential has to be obtainable without asking.** Agent and key
    /// auth need none; a password needs the keyring, which only has it if
    /// the connection opted into `remember_password`. A password typed once
    /// and deliberately not stored cannot be replayed, and silently
    /// prompting for it from a timer would be a password box appearing while
    /// you were reading something else -- so that case reports instead.
    ///
    /// The directory, cursor and marks are preserved: a reconnect the user
    /// did not ask for must not also move them. If the directory has gone
    /// from the server since, the pane reloads onto whatever is there and
    /// says so through the ordinary failed-pane path.
    pub fn reconnect(&mut self, pane: usize) -> Result<String, String> {
        let Some(bookmark) = self.connection.clone() else {
            return Err("the connection dropped, and there is nothing to reopen it from".into());
        };

        let secret = reconnect_secret(&bookmark)?;

        let target = bookmark.target();
        let opened: Result<Box<dyn Vfs>, _> = if target.protocol.is_ssh() {
            ssh::open(&target, secret.as_ref()).map(|fs| Box::new(fs) as Box<dyn Vfs>)
        } else if matches!(target.protocol, Protocol::Rclone) {
            rclone::RcloneFs::open(&target.host).map(|fs| Box::new(fs) as Box<dyn Vfs>)
        } else {
            ftp::open(&target, secret.as_ref(), self.config.connection.timeout())
                .map(|fs| Box::new(fs) as Box<dyn Vfs>)
        };

        let fs = opened.map_err(|e| format!("could not reopen {}: {e}", bookmark.name))?;

        // Swap the backend underneath the pane rather than rebuilding it, so
        // the path, the cursor and the marks survive -- `Pane::new` would
        // start at the top of a freshly listed directory, which is the one
        // thing a reconnect nobody asked for must not do.
        self.panes[pane].replace_vfs(fs);
        self.panes[pane].request_reload();
        self.keepalive_at = Some(Instant::now());

        Ok(bookmark.name)
    }

    // ── File operations ──────────────────────────────────────────────────

    /// Open a text prompt, pre-filled with `input` and the caret at its end.
    fn ask_name(&mut self, kind: PromptKind, input: String) {
        self.overlay = Overlay::Prompt(Prompt {
            kind,
            input: TextInput::new(input),
        });
    }

    fn begin_rename(&mut self) {
        let Some(entry) = self.focused().selected() else {
            self.status = "nothing selected".into();
            return;
        };
        // Pre-filled with the current name, because a rename is usually an
        // edit of one rather than a different name typed from scratch.
        let from = entry.name.clone();
        self.ask_name(PromptKind::Rename { from: from.clone() }, from);
    }

    fn begin_chmod(&mut self) {
        let pane = self.focused();

        if !pane.vfs.capabilities().mode {
            self.status = format!("{} has no permission bits", pane.vfs.scheme());
            self.status_kind = StatusKind::Problem;
            return;
        }

        let Some(entry) = pane.selected() else {
            self.status = "nothing selected".into();
            return;
        };

        // Pre-filled with what the entry has now, so the common edit is one
        // digit rather than remembering the whole thing. Blank when the
        // listing did not carry a mode, which is honest: an empty field
        // cannot be mistaken for a claim about the current permissions.
        let current = entry
            .mode
            .map(|mode| format!("{:03o}", mode & 0o7777))
            .unwrap_or_default();

        self.ask_name(
            PromptKind::Chmod {
                name: entry.name.clone(),
            },
            current,
        );
    }

    /// Ask before deleting, naming exactly what will go.
    ///
    /// Marks win over the cursor, as they do for Enter: marking three things
    /// and pressing delete has to mean those three.
    ///
    /// **This is not the sync's deletion path.** A planned deletion moves to
    /// `.lazysync-backup/`, because a plan can remove files the user never
    /// looked at individually. This one is the file under the cursor, named
    /// in a dialog, so it is a real delete -- and the dialog says `cannot be
    /// undone` rather than implying a safety net that is not there.
    fn begin_delete(&mut self) {
        let pane = self.focus;
        let marks = self.panes[pane].marks().clone();

        let names: Vec<String> = if marks.is_empty() {
            match self.panes[pane].selected() {
                Some(entry) => vec![entry.name.clone()],
                None => {
                    self.status = "nothing selected".into();
                    return;
                }
            }
        } else {
            // Sorted, so the dialog reads the same way twice and a single
            // name is quotable rather than arbitrary.
            let mut names: Vec<String> = marks.into_iter().collect();
            names.sort();
            names
        };

        // Recursion is the part worth saying out loud: "delete docs/" and
        // "delete docs/ and the 400 files under it" are the same keystroke
        // and very different acts.
        let recursive = names.iter().any(|name| {
            self.panes[pane]
                .entries()
                .iter()
                .any(|e| &e.name == name && e.is_dir_like())
        });

        let what = match names.as_slice() {
            [only] if recursive => format!("{only:?} and everything in it"),
            [only] => format!("{only:?}"),
            many if recursive => format!(
                "{} items, including directories and their contents",
                many.len()
            ),
            many => format!("{} items", many.len()),
        };

        self.overlay = Overlay::Question(Question::new(
            format!("Permanently delete {what}? This cannot be undone."),
            Pending::DeleteEntries { pane, names },
            Pending::Nothing,
        ));
    }

    /// Carry out a confirmed delete.
    ///
    /// Every name is attempted even if an earlier one failed: stopping at the
    /// first error would leave the user guessing which of the five files they
    /// marked are still there, and the listing is reloaded either way.
    fn delete_entries(&mut self, pane: usize, names: &[String]) {
        let root = self.panes[pane].path().to_path_buf();
        let mut deleted = 0usize;
        let mut failed: Vec<String> = Vec::new();

        for name in names {
            let path = root.join(name);
            let is_dir = self.panes[pane].vfs.is_dir(&path);

            let result = if is_dir {
                self.panes[pane].vfs.remove_dir_all(&path)
            } else {
                self.panes[pane].vfs.remove_file(&path)
            };

            match result {
                Ok(()) => deleted += 1,
                Err(e) => failed.push(format!("{name}: {e}")),
            }
        }

        self.panes[pane].clear_marks();
        self.panes[pane].request_reload();
        self.after_pane_changed(pane);

        if failed.is_empty() {
            self.status = match names {
                [only] => format!("deleted {only}"),
                _ => format!("deleted {deleted} items"),
            };
            self.status_kind = StatusKind::Answer;
        } else {
            // The count first, so a partial success is not read as a total
            // failure -- four of five gone is a different situation.
            self.status = format!("deleted {deleted}, failed: {}", failed.join("; "));
            self.status_kind = StatusKind::Problem;
        }
    }

    /// Reload the other pane too, when the two are coupled.
    ///
    /// Creating a directory under synchronized browsing does not create it on
    /// the other side -- that is a sync, and syncs are planned and confirmed.
    /// But the follower may be *ghosting* on the path that just appeared, and
    /// a ghost that has become real should stop pretending.
    fn after_pane_changed(&mut self, pane: usize) {
        if !self.sync_browse {
            return;
        }
        let other = 1 - pane;
        if self.panes[other].is_ghost() {
            self.follow_after_change();
        }
    }

    fn follow_after_change(&mut self) {
        let leader =
            sync_browse::leader_side(self.config.sync_browse.leader, Side::from_index(self.focus))
                .index();
        let outcome = self.follow(leader);
        tracing::debug!("follower pane {}: {outcome:?}", 1 - leader);
    }

    /// Validate a name typed into a new-file, new-directory or rename prompt.
    ///
    /// A name, not a path. `../etc/passwd` typed into "new file" is either a
    /// mistake or an attempt, and either way the prompt said *name* -- so a
    /// separator is refused rather than quietly creating something one
    /// directory up. Creating nested paths is what `A` twice is for.
    fn check_name(name: &str) -> Result<(), String> {
        if name.is_empty() {
            return Err("a name is required".into());
        }
        if name == "." || name == ".." {
            return Err(format!("{name:?} is not a name"));
        }
        if name.contains('/') || name.contains('\\') {
            return Err("a name, not a path: no slashes".into());
        }
        Ok(())
    }

    /// Create an empty file in the focused pane.
    ///
    /// Via `write_from` with an empty reader rather than a dedicated trait
    /// method: every backend already has to implement it, and "create" and
    /// "write nothing" are the same operation everywhere.
    fn create_file(&mut self, name: &str) {
        if let Err(why) = Self::check_name(name) {
            self.status = why;
            self.status_kind = StatusKind::Problem;
            return;
        }

        let pane = self.focus;
        let path = self.panes[pane].path().join(name);

        if self.panes[pane].entries().iter().any(|e| e.name == name) {
            self.status = format!("{name} already exists");
            self.status_kind = StatusKind::Problem;
            return;
        }

        let metadata = WriteMetadata {
            size: 0,
            mtime: None,
            mode: None,
        };
        let mut empty: &[u8] = &[];

        match self.panes[pane]
            .vfs
            .write_from(&path, &metadata, &mut empty)
        {
            Ok(_) => {
                self.panes[pane].request_reload_selecting(name);
                self.after_pane_changed(pane);
                self.status = format!("created {name}");
                self.status_kind = StatusKind::Answer;
            }
            Err(e) => {
                self.status = format!("could not create {name}: {e}");
                self.status_kind = StatusKind::Problem;
            }
        }
    }

    fn create_directory(&mut self, name: &str) {
        if let Err(why) = Self::check_name(name) {
            self.status = why;
            self.status_kind = StatusKind::Problem;
            return;
        }

        let pane = self.focus;
        let path = self.panes[pane].path().join(name);

        if self.panes[pane].entries().iter().any(|e| e.name == name) {
            self.status = format!("{name} already exists");
            self.status_kind = StatusKind::Problem;
            return;
        }

        match self.panes[pane].vfs.create_dir(&path) {
            Ok(()) => {
                self.panes[pane].request_reload_selecting(name);
                self.after_pane_changed(pane);
                self.status = format!("created {name}/");
                self.status_kind = StatusKind::Answer;
            }
            Err(e) => {
                self.status = format!("could not create {name}: {e}");
                self.status_kind = StatusKind::Problem;
            }
        }
    }

    /// Rename `from` to `to` in the focused pane.
    ///
    /// The target is checked first. POSIX `rename(2)` replaces silently, and
    /// a file manager that loses a file because you typed a name that was
    /// already taken is not one anybody trusts twice -- so an existing target
    /// is refused here rather than left to the backend, whose behaviour
    /// varies (SFTP's rename refuses, the local one does not).
    fn rename_entry(&mut self, from: &str, to: &str) {
        if let Err(why) = Self::check_name(to) {
            self.status = why;
            self.status_kind = StatusKind::Problem;
            return;
        }
        if from == to {
            self.status.clear();
            return;
        }

        let pane = self.focus;
        if self.panes[pane].entries().iter().any(|e| e.name == to) {
            self.status = format!("{to} already exists");
            self.status_kind = StatusKind::Problem;
            return;
        }

        let root = self.panes[pane].path().to_path_buf();
        match self.panes[pane]
            .vfs
            .rename(&root.join(from), &root.join(to))
        {
            Ok(()) => {
                self.panes[pane].request_reload_selecting(to);
                self.after_pane_changed(pane);
                self.status = format!("renamed to {to}");
                self.status_kind = StatusKind::Answer;
            }
            Err(e) => {
                self.status = format!("could not rename {from}: {e}");
                self.status_kind = StatusKind::Problem;
            }
        }
    }

    /// Apply an octal mode typed at the chmod prompt.
    fn chmod_entry(&mut self, name: &str, input: &str) {
        let text = input.trim();
        let Ok(mode) = u32::from_str_radix(text, 8) else {
            self.status = format!("{text:?} is not an octal mode, e.g. 644 or 2755");
            self.status_kind = StatusKind::Problem;
            return;
        };
        // Four digits is the whole permission word including setuid/sticky.
        // Anything longer is a typo rather than a mode nobody has.
        if text.len() > 4 || mode > 0o7777 {
            self.status = format!("{text} is out of range; three or four octal digits");
            self.status_kind = StatusKind::Problem;
            return;
        }

        let pane = self.focus;
        let path = self.panes[pane].path().join(name);

        match self.panes[pane].vfs.set_mode(&path, mode) {
            Ok(()) => {
                self.panes[pane].request_reload_selecting(name);
                self.status = format!("{name} is now {mode:03o}");
                self.status_kind = StatusKind::Answer;
            }
            Err(e) => {
                self.status = format!("could not change {name}: {e}");
                self.status_kind = StatusKind::Problem;
            }
        }
    }

    // ── Editing ──────────────────────────────────────────────────────────

    /// Prepare to open the selected file in an editor.
    ///
    /// Everything that can fail happens here, before the terminal is given
    /// away: no editor configured, a directory selected, a file too large,
    /// a download that failed. Handing the screen to a child process and
    /// *then* discovering there is nothing to edit would leave the user
    /// looking at their shell wondering what happened.
    fn begin_edit(&mut self) {
        match self.prepare_edit() {
            Ok(EditPlan::Edit(request)) => {
                self.status = format!("editing {}...", request.local.display());
                self.edit_request = Some(request);
            }
            // Not text, and `[editor] text_only` is on. It goes where
            // `OpenExternal` would have sent it -- detached, no terminal, no
            // round trip, because a file the editor will not be opening is
            // not one lazysync is going to write back either.
            Ok(EditPlan::Desktop {
                path,
                name,
                fetched,
            }) => match launch_opener(&path) {
                Ok(program) => {
                    self.status = opened_message(&name, program, fetched);
                    self.status_kind = StatusKind::Answer;
                }
                Err(why) => {
                    self.status = why;
                    self.status_kind = StatusKind::Problem;
                }
            },
            Err(why) => {
                self.status = why;
                self.status_kind = StatusKind::Problem;
            }
        }
    }

    /// What the edit key would do, without doing any of it.
    ///
    /// Public so that the routing can be tested by its *decision*: the
    /// `Desktop` branch ends in `xdg-open`, and a test that drove it to
    /// completion would launch whatever the developer's desktop opens a PNG
    /// with, on every `cargo test`.
    pub fn plan_edit(&mut self) -> Result<EditPlan, String> {
        self.prepare_edit()
    }

    fn prepare_edit(&mut self) -> Result<EditPlan, String> {
        let pane = self.focus;

        let Some(entry) = self.panes[pane].selected().cloned() else {
            return Err("nothing selected".into());
        };
        if entry.is_dir_like() {
            return Err(format!("{} is a directory", entry.name));
        }

        let max = self.config.editor.max_bytes;
        if max > 0 && entry.size > max {
            return Err(format!(
                "{} is {} and the editor limit is {} -- raise [editor] max_bytes",
                entry.name,
                crate::ui::format_size(entry.size),
                crate::ui::format_size(max)
            ));
        }

        let program = self.editor_command()?;
        let remote = self.panes[pane].path().join(&entry.name);
        let text_only = self.config.editor.text_only;

        // A local file is edited where it lies. Copying it to a scratch
        // directory and back would turn an edit into a replace: inodes,
        // hard links and anything watching the file would all see something
        // that did not happen.
        if !self.panes[pane].vfs.has_session() && self.panes[pane].vfs.scheme() == "local" {
            if text_only && !looks_like_text(&remote) {
                return Ok(EditPlan::Desktop {
                    path: remote,
                    name: entry.name,
                    fetched: false,
                });
            }

            return Ok(EditPlan::Edit(EditRequest {
                command: with_path(&program, &remote),
                local: remote,
                origin: None,
                before: (entry.size, entry.mtime),
            }));
        }

        let (scratch, local) = fetch_for_edit(self.panes[pane].vfs.as_mut(), &remote, &entry.name)?;

        // Sniffed after the fetch rather than before. Reading the first few
        // kilobytes over the wire first would be the tidier-sounding order
        // and is a worse trade: it is an extra round trip on every text file
        // -- the common case -- to save a download on a binary one, which
        // `max_bytes` has already capped. The copy is thrown away either way.
        if text_only && !looks_like_text(&local) {
            // The copy we just fetched is handed over rather than thrown
            // away and fetched again: it is already here, and this is the
            // same scratch directory the viewer would need either way. It
            // moves from the edit path's prompt cleanup to the retained
            // list, because nothing will tell us when the viewer is done.
            seal_copy(&local);
            self.retained_scratch.push(scratch);
            return Ok(EditPlan::Desktop {
                path: local,
                name: entry.name,
                fetched: true,
            });
        }

        let before = local_stamp(&local);

        Ok(EditPlan::Edit(EditRequest {
            command: with_path(&program, &local),
            local,
            origin: Some(EditOrigin {
                pane,
                path: remote,
                name: entry.name,
                remote_before: (entry.size, entry.mtime),
                scratch,
            }),
            before,
        }))
    }

    /// What to run, from `[editor] command` or the environment.
    fn editor_command(&self) -> Result<Vec<String>, String> {
        if !self.config.editor.command.is_empty() {
            return Ok(self.config.editor.command.clone());
        }

        // `$VISUAL` before `$EDITOR`, which is the older convention and the
        // right way round: `$EDITOR` may be `ed` on a machine whose
        // `$VISUAL` is the full-screen one you actually want.
        for name in ["VISUAL", "EDITOR"] {
            let Some(value) = std::env::var_os(name) else {
                continue;
            };
            let value = value.to_string_lossy();
            let words: Vec<String> = value.split_whitespace().map(ToOwned::to_owned).collect();
            if !words.is_empty() {
                return Ok(words);
            }
        }

        Err("no editor: set $VISUAL, $EDITOR, or [editor] command".into())
    }

    /// The editor has exited. Put the file back if it changed.
    ///
    /// Called by the event loop once the terminal is lazysync's again, so
    /// anything reported here is on a screen the user can see.
    pub fn finish_edit(&mut self, request: EditRequest) {
        let outcome = self.apply_edit(&request);

        // The scratch directory goes whatever happened, including when the
        // upload was refused -- the copy is lazysync's, and leaving a
        // server's file in a temp directory because an error path returned
        // early is exactly the thing `OpenExternal` refuses to do.
        if let Some(origin) = &request.origin {
            if let Err(e) = fs::remove_dir_all(&origin.scratch) {
                tracing::warn!("could not remove {}: {e}", origin.scratch.display());
            }
        }

        match outcome {
            Ok(message) => {
                self.status = message;
                self.status_kind = StatusKind::Answer;
            }
            Err(why) => {
                self.status = why;
                self.status_kind = StatusKind::Problem;
            }
        }
    }

    fn apply_edit(&mut self, request: &EditRequest) -> Result<String, String> {
        let after = local_stamp(&request.local);

        let Some(origin) = &request.origin else {
            // A local file was edited in place; there is nothing to send.
            // The pane still reloads, because the size and mtime on screen
            // are now stale.
            let pane = self.focus;
            self.panes[pane].request_reload();
            return Ok(if after == request.before {
                "unchanged".into()
            } else {
                format!("saved {}", request.local.display())
            });
        };

        if after == request.before {
            // Nothing was written, so nothing is uploaded. Re-sending an
            // identical file would give it a new mtime on the server and
            // make the next sync think it had changed.
            return Ok(format!("{} unchanged", origin.name));
        }

        // The destination is re-checked immediately before it is written,
        // which is the same discipline the native executor follows: a file
        // somebody else wrote while you had the editor open must not be
        // silently replaced by a copy made before theirs.
        let current = self.panes[origin.pane]
            .vfs
            .stat(&origin.path)
            .map_err(|e| format!("could not re-check {}: {e}", origin.name))?;

        if (current.size, current.mtime) != origin.remote_before {
            return Err(format!(
                "{} changed on the server while you were editing; your copy is not uploaded",
                origin.name
            ));
        }

        let mut file = fs::File::open(&request.local)
            .map_err(|e| format!("could not read the edited copy: {e}"))?;
        let metadata = WriteMetadata {
            size: after.0,
            mtime: None,
            mode: current.mode,
        };

        self.panes[origin.pane]
            .vfs
            .write_from(&origin.path, &metadata, &mut file)
            .map_err(|e| format!("could not upload {}: {e}", origin.name))?;

        self.panes[origin.pane].request_reload_selecting(&origin.name);

        Ok(format!("uploaded {}", origin.name))
    }

    /// Hand the selected file to whatever the desktop opens it with.
    ///
    /// **Local files only.** Opening a remote one means downloading it to a
    /// temporary path first, and then answering questions this function has
    /// no good answer to: where the copy lives, who deletes it, whether an
    /// edit to it means anything. A file manager that silently leaves copies
    /// of a server's files in `/tmp` is one you cannot audit, so this says
    /// what it cannot do instead.
    ///
    /// **Launched detached, with no terminal.** lazysync still owns this
    /// one: it is in raw mode on the alternate screen, and a child writing
    /// to the same cells would draw over a UI that does not know to repaint.
    /// So stdio is null and the child is not waited for -- which makes this
    /// a GUI-handler feature, and makes a terminal-based handler fail
    /// visibly rather than corrupt the display.
    ///
    /// Only the spawn is reported. Whether the handler then liked the file
    /// is between it and the user; by the time it exits, lazysync is no
    /// longer the thing they are looking at.
    fn open_external(&mut self) {
        let pane = self.focus;

        let Some(entry) = self.panes[pane].selected().cloned() else {
            self.status = "nothing selected".into();
            return;
        };
        if entry.is_dir_like() {
            self.status = format!("{} is a directory", entry.name);
            self.status_kind = StatusKind::Problem;
            return;
        }

        let (path, fetched) = match self.local_copy_for(pane, &entry) {
            Ok(result) => result,
            Err(why) => {
                self.status = why;
                self.status_kind = StatusKind::Problem;
                return;
            }
        };

        match launch_opener(&path) {
            Ok(program) => {
                self.status = opened_message(&entry.name, program, fetched);
                self.status_kind = StatusKind::Answer;
            }
            Err(why) => {
                self.status = why;
                self.status_kind = StatusKind::Problem;
            }
        }
    }

    /// A path on this machine for `entry`, fetching it if it is not here.
    ///
    /// A local file is handed over where it lies; nothing is copied, so the
    /// handler sees the real file and an editor among the handlers edits
    /// the real thing.
    ///
    /// **A remote one is fetched into a scratch directory that lazysync
    /// keeps until it exits**, which is the whole difficulty. `xdg-open`
    /// returns as soon as it has handed off, while the viewer it started
    /// goes on reading -- so deleting the copy when this returns would pull
    /// the file out from under the program that was just opened. The
    /// directory is therefore retained in [`Self::retained_scratch`] and
    /// removed by `Drop`, which is the latest moment that is still
    /// lazysync's responsibility.
    ///
    /// That is a real cost and is the reason this was refused before: a
    /// file fetched at 10:00 sits in `/tmp` until the program is closed. It
    /// is bounded -- one directory per open, `0700`, gone on exit -- and
    /// bounded is the difference between a temp file and a leak.
    fn local_copy_for(&mut self, pane: usize, entry: &Entry) -> Result<(PathBuf, bool), String> {
        let remote = self.panes[pane].path().join(&entry.name);

        if !self.panes[pane].vfs.has_session() && self.panes[pane].vfs.scheme() == "local" {
            return Ok((remote, false));
        }

        // The same ceiling the editor uses, and for the same reason: this
        // downloads before anything can happen, and a 4 GB film fetched to
        // a temp directory with no progress bar is not an accident worth
        // allowing. Named in the message, because raising it is the fix.
        let max = self.config.editor.max_bytes;
        if max > 0 && entry.size > max {
            return Err(format!(
                "{} is {} and the fetch limit is {} -- raise [editor] max_bytes",
                entry.name,
                crate::ui::format_size(entry.size),
                crate::ui::format_size(max)
            ));
        }

        let (scratch, local) = fetch_for_edit(self.panes[pane].vfs.as_mut(), &remote, &entry.name)?;
        seal_copy(&local);
        self.retained_scratch.push(scratch);
        Ok((local, true))
    }

    /// What Enter on a file syncs with.
    ///
    /// The connection's own setting first, then the mode of its sync profile
    /// if it has one. The fallback is there because a connection that
    /// already says "this is a push target" in `[profiles.deploy]` has
    /// answered this question, and making it answer twice is how the two end
    /// up disagreeing.
    pub fn default_sync_mode(&self) -> Option<SyncMode> {
        self.default_sync.or_else(|| {
            let name = self.active_profile.as_ref()?;
            Some(self.config.profiles.get(name)?.mode)
        })
    }

    /// Enter a row in union view.
    ///
    /// Both panes move: the side that has the directory navigates into it,
    /// and the side that does not ghosts at the same relative path. That is
    /// what makes a remote-only directory reachable while keeping the panes
    /// coupled.
    fn enter_union_row(&mut self) {
        let rows = self.union_rows();
        let Some(row) = rows.get(self.union_cursor) else {
            return;
        };
        if !row.is_dir_like() {
            self.status = "not a directory".into();
            return;
        }

        let name = row.name.clone();
        for pane in &mut self.panes {
            let target = pane.path().join(&name);
            if pane.has_dir(&target) {
                pane.navigate_to(target);
            } else {
                pane.ghost_at(target);
            }
        }

        self.union_cursor = 0;
        self.desynced = false;
        self.status = format!("entered {name}");
    }

    fn go_parent(&mut self) {
        if self.union_view {
            for pane in &mut self.panes {
                pane.parent();
            }
            self.union_cursor = 0;
            return;
        }

        if self.focused_mut().parent().is_none() {
            self.status = "already at the root".into();
            return;
        }
        self.after_leader_moved();
    }

    fn navigate(&mut self, path: PathBuf) {
        self.focused_mut().navigate_to(path);
        self.after_leader_moved();
    }

    /// Keep the other pane in step after the focused pane moved.
    fn after_leader_moved(&mut self) {
        if !self.sync_browse {
            return;
        }

        let leader_index =
            sync_browse::leader_side(self.config.sync_browse.leader, Side::from_index(self.focus))
                .index();

        // Only the leader's movement propagates. With `leader = "local"`,
        // navigating the remote pane deliberately does not drag the local one.
        if leader_index != self.focus {
            return;
        }

        let follower_index = 1 - leader_index;
        let outcome = self.follow(leader_index);
        tracing::debug!("follower pane {follower_index}: {outcome:?}");
        self.report(outcome, follower_index);
    }

    /// Run the follow, splitting the pane array so leader and follower can
    /// both be borrowed mutably.
    fn follow(&mut self, leader: usize) -> Followed {
        let on_missing = self.config.sync_browse.on_missing;
        let (first, second) = self.panes.split_at_mut(1);

        if leader == 0 {
            sync_browse::follow(&mut first[0], &mut second[0], on_missing)
        } else {
            sync_browse::follow(&mut second[0], &mut first[0], on_missing)
        }
    }

    fn report(&mut self, outcome: Followed, follower: usize) {
        self.desynced = matches!(outcome, Followed::Desynced);

        match outcome {
            Followed::Moved(_) => self.status.clear(),
            // Said plainly, because the panes are deliberately not moving
            // together and that would otherwise look like the feature had
            // broken. The second half is the part that matters: it tells you
            // the pairing is still there and you do not have to reopen the
            // connection to get it back.
            //
            // The follower climbs with the leader now, so this is no longer
            // "you left the paired root" -- it is the one ascent with nowhere
            // to go, the follower already standing at the top of its own
            // side.
            Followed::OutsideRoot => {
                self.status = format!(
                    "the {} pane is at its root -- go back down to re-couple",
                    side_label(follower)
                );
            }
            // No path in these two: the status bar already shows the shared
            // relative path, and an absolute temp path would push everything
            // else off the line.
            Followed::Ghosted(_) => {
                self.status = format!("not present in the {} pane", side_label(follower));
            }
            Followed::Created(path) => {
                self.status = format!(
                    "created {}",
                    path.file_name().map_or_else(
                        || path.display().to_string(),
                        |n| n.to_string_lossy().into_owned()
                    )
                );
            }
            Followed::Desynced => {
                self.status = "panes are out of step".into();
            }
            Followed::NeedsPermission(path) => {
                self.overlay = Overlay::Question(Question::new(
                    format!("{} does not exist here. Create it?", path.display()),
                    Pending::CreateDir {
                        pane: follower,
                        path: path.clone(),
                    },
                    Pending::GhostAt {
                        pane: follower,
                        path,
                    },
                ));
            }
        }
    }

    /// Move the other pane here once, without turning synchronized browsing
    /// on. The quickest way to line two trees up before a sync.
    fn align_other_pane_once(&mut self) {
        let other = self.other_index();
        self.panes[self.focus].reanchor();
        self.panes[other].reanchor();

        let here = self.panes[self.focus].path().to_path_buf();
        self.status = format!("other pane anchored to {}", here.display());
    }

    fn toggle_sync_browse(&mut self) {
        self.sync_browse = !self.sync_browse;

        if self.sync_browse {
            // Anchor where the panes already are, rather than yanking one of
            // them somewhere the user did not ask to go.
            sync_browse::anchor_both(&mut self.panes);
            self.desynced = false;
            self.status = "synchronized browsing on".into();
        } else {
            self.status = "synchronized browsing off".into();
        }
    }

    fn toggle_union_view(&mut self) {
        self.union_view = !self.union_view;
        self.union_cursor = 0;

        if self.union_view {
            // Union rows are only meaningful against a shared anchor, so turn
            // synchronized browsing on with it rather than merging two
            // unrelated directories.
            if !self.sync_browse {
                self.sync_browse = true;
                sync_browse::anchor_both(&mut self.panes);
            }
            self.status = "union view on: L local only, R remote only".into();
        } else {
            self.status = "union view off".into();
        }
    }

    // ── Search helpers ───────────────────────────────────────────────────

    fn search(&mut self, query: &str, forward: bool, skip_current: bool) {
        let found = self.focused_mut().search_from(query, forward, skip_current);
        if !found {
            self.status = format!("no match for {query:?}");
        } else {
            self.status.clear();
            // A match is a cursor move like any other, so the other pane
            // keeps up with it rather than only with the arrow keys.
            self.after_cursor_moved(self.focus);
        }
    }

    fn repeat_search(&mut self, forward: bool) {
        let Some(query) = self.focused().search.clone() else {
            self.status = "nothing to search for yet".into();
            return;
        };
        self.search(&query, forward, true);
    }
}

/// How loudly the status line should say something.
///
/// It exists because a key press that produces only a message looked exactly
/// like the furniture beside it. Pressing sync and getting "nothing to push"
/// was reported as *nothing happening*, with the message on screen at the
/// time: it rendered in the ordinary foreground colour, immediately after
/// the mode badge, the path and the counters, all of which are also ordinary
/// foreground. An answer that is indistinguishable from a label is not an
/// answer anybody reads.
///
/// So the line now distinguishes what it is doing. Three levels is enough --
/// finer grades would be a palette nobody can learn.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum StatusKind {
    /// Ambient: where you are, what mode is on. True whether or not you did
    /// anything, and safe to ignore.
    #[default]
    Note,
    /// The direct answer to the key just pressed. Highlighted, because this
    /// is the case where silence reads as a broken binding.
    Answer,
    /// Something was refused or failed, and nothing happened as a result.
    Problem,
}

/// What to say when a plan came back empty.
///
/// Three things have to be in it, and the old message had none of them.
///
/// **What was examined.** "The trees already match" is a claim about the
/// whole directory, and when marks scoped the plan it is simply untrue --
/// nothing outside the marks was looked at. A message that overstates its
/// own coverage is how somebody concludes a file is up to date when it was
/// never compared.
///
/// **How many.** One marked file reads differently from nine, and the
/// singular is the common case: you mark the thing you just edited.
///
/// **What "match" actually meant.** This is the one that prompted the
/// change. Over FTP the comparison degrades to size alone -- the protocol
/// reports timestamps but cannot set them, so comparing them would mark
/// every uploaded file as changed on the next run. An edit that leaves the
/// byte count the same is therefore invisible, and being told "already in
/// sync" with no mention of that is the application sounding certain about
/// something it did not check. So the rule that was actually applied is
/// named whenever it is not the one the config asked for.
fn nothing_to_do(
    mode: SyncMode,
    scoped_names: &[String],
    method: crate::sync::compare::Method,
    config: &Config,
) -> String {
    let what = match scoped_names {
        [] => format!("nothing to {} -- the trees already match", mode.label()),
        [one] => format!("{one} is already in sync"),
        many => format!("all {} marked items are already in sync", many.len()),
    };

    // Only when the rule differs from the one requested. Announcing
    // "compared by size+mtime" on every no-op would be noise, and noise is
    // what stops the one that matters from being read.
    use crate::{config::CompareMethod, sync::compare::Method};
    let requested = match config.compare.method {
        CompareMethod::SizeMtime => Method::SizeMtime,
        CompareMethod::SizeOnly => Method::SizeOnly,
        CompareMethod::Checksum => Method::Checksum,
    };
    if method == requested {
        return what;
    }
    format!("{what} -- compared by {} only", method.describe())
}

/// The editor command with the file appended.
fn with_path(program: &[String], path: &Path) -> Vec<String> {
    let mut command = program.to_vec();
    command.push(path.display().to_string());
    command
}

/// Size and mtime of a local file, for telling "the editor wrote" from
/// "the editor was opened and closed".
///
/// Both, because either alone is defeatable: an edit that keeps the length
/// is common in a config file, and an editor that writes the same bytes back
/// still moves the mtime. `None` for a file that is not there -- an editor
/// that deleted it has changed something.
fn local_stamp(path: &Path) -> (u64, Option<DateTime<Utc>>) {
    match fs::metadata(path) {
        Ok(meta) => (meta.len(), meta.modified().ok().map(DateTime::from)),
        Err(_) => (0, None),
    }
}

impl Drop for App {
    /// Remove the scratch copies handed to desktop handlers.
    ///
    /// `Drop` rather than a `cleanup()` the event loop calls, because this
    /// has to happen on the way out of a panic too -- and because a cleanup
    /// method is a thing a future caller can forget while the files it
    /// forgets are somebody's server's.
    ///
    /// Best effort, and silent apart from the log: lazysync is exiting, the
    /// screen may already be gone, and a message nobody can read is not
    /// worth failing an exit over.
    fn drop(&mut self) {
        for dir in &self.retained_scratch {
            if let Err(e) = fs::remove_dir_all(dir) {
                tracing::warn!("could not remove {}: {e}", dir.display());
            }
        }
    }
}

/// Make a fetched copy read-only before handing it to the desktop.
///
/// **This is the fix for a hazard the fetch itself created.** A desktop
/// handler is not waited for, so a remote file given to one is a copy
/// lazysync deletes on exit -- and several of the handlers people have
/// configured for text are *editors*: Zed on `text/plain`, marktext on
/// `text/markdown`. Opening a remote note in one, typing, saving, and
/// losing the lot when lazysync quits is a worse outcome than the refusal
/// this replaced.
///
/// A read-only copy puts the warning where it will actually be read: in the
/// program that was about to eat the work, at the moment it tries. A status
/// line in a TUI behind a GUI window is not where anybody is looking.
///
/// It is a strong signal rather than a guarantee -- an editor that offers
/// to force the write can still do it, though by then it has said the file
/// is read-only and been told to go ahead. Paired with the status line
/// below, which is lazysync saying it too.
///
/// Deleting the copy later is unaffected: unlinking needs write permission
/// on the *directory*, which is still ours.
///
/// Failure is logged and not reported. The file opens either way, and an
/// error about permissions on a temporary file is noise next to the thing
/// the user asked for.
fn seal_copy(path: &Path) {
    let sealed = fs::metadata(path).and_then(|meta| {
        let mut perms = meta.permissions();
        perms.set_readonly(true);
        fs::set_permissions(path, perms)
    });

    if let Err(e) = sealed {
        tracing::warn!("could not make {} read-only: {e}", path.display());
    }
}

/// What to say after handing a file to the desktop.
///
/// The fetched case has to say that nothing comes back. "Opened" is true of
/// both and sufficient for a local file, where the handler has the real
/// thing and a save is a save.
fn opened_message(name: &str, program: &'static str, fetched: bool) -> String {
    if fetched {
        format!("opened a read-only copy of {name} with {program} -- edits there do not come back")
    } else {
        format!("opened {name} with {program}")
    }
}

/// Whether `path` looks like text, by the rule `git` uses.
///
/// A NUL byte anywhere in the first 8000 bytes means binary. It is a
/// heuristic and is named as one, but it is the same heuristic `git diff`
/// decides to print `Binary files differ` with, so a file lazysync calls
/// binary is one most of the toolchain already agrees about.
///
/// Deliberately not an extension list: that is a thing to keep up to date
/// for ever, it is wrong about a `.log` full of protobuf, and it is wrong
/// again about a shell script with no extension at all.
///
/// Two edges worth knowing. An **empty file is text** -- there is no NUL in
/// nothing, and the file you just made with `a` should open in the editor.
/// **UTF-16 reads as binary**, because it is full of NULs; so does a file
/// whose first 8000 bytes are clean but which turns binary later. Both are
/// the cost of looking at a prefix, which is what makes this cheap enough
/// to do on every keypress.
///
/// Unreadable counts as text, so the editor is what reports the problem.
/// Refusing here would mean two different messages for one broken file.
fn looks_like_text(path: &Path) -> bool {
    use std::io::Read;

    let Ok(mut file) = fs::File::open(path) else {
        return true;
    };

    let mut head = [0u8; 8000];
    match file.read(&mut head) {
        Ok(read) => !head[..read].contains(&0),
        Err(_) => true,
    }
}

/// Download `remote` into a fresh scratch directory for editing.
///
/// Returns the directory and the file inside it. The directory is the unit
/// of cleanup: one `remove_dir_all` takes the copy with it, and a name
/// collision with another lazysync is impossible because `TempDir` makes a
/// unique one.
///
/// The copy keeps the original's *name*, because the editor will show it in
/// its title bar and syntax-highlight by its extension -- `tmpfile.XXXX`
/// would lose both.
fn fetch_for_edit(
    vfs: &mut dyn Vfs,
    remote: &Path,
    name: &str,
) -> Result<(PathBuf, PathBuf), String> {
    let scratch = tempfile::Builder::new()
        .prefix("lazysync-edit-")
        .tempdir()
        .map_err(|e| format!("could not make a scratch directory: {e}"))?
        // Kept rather than dropped: the editor runs long after this returns,
        // so the directory outlives the guard and `finish_edit` removes it.
        .keep();

    let local = scratch.join(name);
    let mut file = fs::File::create(&local).map_err(|e| {
        let _ = fs::remove_dir_all(&scratch);
        format!("could not create the scratch copy: {e}")
    })?;

    if let Err(e) = vfs.read_into(remote, &mut file) {
        let _ = fs::remove_dir_all(&scratch);
        return Err(format!("could not fetch {name}: {e}"));
    }

    Ok((scratch, local))
}

/// Whether a failed connection should offer to forget the saved password.
///
/// Only for a refused credential, and only when there is something saved to
/// forget. A timeout, a refused connection or a rejected certificate says
/// nothing about whether the password is right, and offering to throw it away
/// on any of those invites the user to delete a working credential while
/// chasing an unrelated failure.
const fn offer_to_forget(error: &VfsError, stored: bool) -> bool {
    stored && matches!(error, VfsError::AuthFailed(_))
}

/// Whether opening a connection has to stop and ask for a password.
///
/// The question is whether one is *in hand*, not whether `remember_password`
/// is ticked. That box used to decide it, which made it mean "never ask" --
/// so a bookmark whose password had never been saved (the first open after
/// ticking it, or a machine with no keyring running) connected with no
/// password at all. A server answers that with `530 Login incorrect`, which
/// reads as a wrong password rather than a missing one, and retrying cannot
/// help because nothing ever asks.
///
/// A function so that the rule can be tested without a credential store: the
/// lookup is the caller's job, and `stored` is its answer.
const fn must_ask_for_password(auth: AuthMethod, stored: bool) -> bool {
    auth.needs_secret_upfront() && !stored
}

/// The credential a silent reconnect would use, or why there isn't one.
///
/// This is the whole of what decides whether auto-reconnect can happen
/// without the user, so it is a function rather than four lines inside
/// [`App::reconnect`]: the answer depends on a keyring lookup and an auth
/// method, and both halves are worth pinning.
///
/// `Ok(None)` is the common case and not a failure -- agent and key auth
/// need no secret at all, which is exactly why they are the auth methods a
/// reconnect can be silent for.
fn reconnect_secret(bookmark: &Bookmark) -> Result<Option<Secret>, String> {
    if !bookmark.auth.needs_secret_upfront() {
        return Ok(None);
    }

    secrets::get(&bookmark.name).map(Some).ok_or_else(|| {
        format!(
            "{} dropped; its password is not in the keyring, so reopen it yourself",
            bookmark.name
        )
    })
}

/// Start the desktop's handler for `path`, and return the program used.
///
/// One opener per platform, named rather than probed: `xdg-open` is the
/// freedesktop entry point, `open` is macOS's, and Windows has no program at
/// all -- `start` is a `cmd` builtin, which is why that arm goes through
/// `cmd /C` and the others do not.
///
/// stdio is null in all three directions. stdout and stderr because a child
/// writing to this terminal writes on top of a TUI that will not know to
/// repaint; stdin because an inherited one puts the child in competition
/// with the event loop for keystrokes.
///
/// Spawned and not waited for. `xdg-open` returns once it has handed off,
/// but the handler it started outlives it, and blocking the UI until
/// somebody closes an image viewer is not what the key means.
fn launch_opener(path: &Path) -> Result<&'static str, String> {
    use std::process::{Command, Stdio};

    #[cfg(target_os = "macos")]
    let (program, args): (&str, Vec<&std::ffi::OsStr>) = ("open", vec![path.as_os_str()]);
    #[cfg(target_os = "windows")]
    let (program, args): (&str, Vec<&std::ffi::OsStr>) = (
        "cmd",
        vec![
            "/C".as_ref(),
            "start".as_ref(),
            // `start` reads a bare first argument as the new window's title,
            // so it is given an empty one and the path comes second.
            "".as_ref(),
            path.as_os_str(),
        ],
    );
    #[cfg(not(any(target_os = "macos", target_os = "windows")))]
    let (program, args): (&str, Vec<&std::ffi::OsStr>) = ("xdg-open", vec![path.as_os_str()]);

    Command::new(program)
        .args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .map(|_| program)
        .map_err(|e| format!("{program}: {e}"))
}

/// Which side a pane index refers to, for titles.
pub const fn side_label(index: usize) -> &'static str {
    if index == PaneSide::Local.index() {
        "local"
    } else {
        "remote"
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{config::CompareMethod, sync::compare::Method};

    fn config_with(method: CompareMethod) -> Config {
        let mut config = Config::default();
        config.compare.method = method;
        config
    }

    mod asking_for_a_password {
        use super::*;
        use crate::connection::AuthMethod;

        /// The reported bug. "Remember password" on a connection whose
        /// password has never been stored meant the session went out with no
        /// password at all, and the server said `530 Login incorrect`.
        #[test]
        fn a_remembered_password_that_is_not_there_is_still_asked_for() {
            assert!(must_ask_for_password(AuthMethod::Password, false));
        }

        #[test]
        fn a_password_already_in_hand_is_not_asked_for_again() {
            assert!(!must_ask_for_password(AuthMethod::Password, true));
        }

        /// Agent and key auth never prompt, with or without a keyring entry:
        /// lazysync has no use for a password on either, and asking for one
        /// would be asking for something it would then throw away.
        #[test]
        fn auth_that_needs_no_secret_never_asks() {
            for auth in [AuthMethod::Agent, AuthMethod::Key] {
                assert!(!must_ask_for_password(auth, false));
                assert!(!must_ask_for_password(auth, true));
            }
        }

        /// The dead end this closes: a saved password the server refuses is
        /// unreachable from the UI, so every retry resends it.
        #[test]
        fn a_refused_saved_password_is_offered_up_for_forgetting() {
            let refused = VfsError::AuthFailed("530 Login incorrect".into());
            assert!(offer_to_forget(&refused, true));
        }

        /// With nothing saved, the password came from the prompt, and the
        /// prompt is already the way to try another one.
        #[test]
        fn nothing_saved_means_nothing_to_offer() {
            let refused = VfsError::AuthFailed("530 Login incorrect".into());
            assert!(!offer_to_forget(&refused, false));
        }

        /// And no other failure may lead to that question. A timeout or a
        /// rejected certificate says nothing about the password, and a user
        /// who answers yes while chasing one of those has thrown away a
        /// credential that was working.
        #[test]
        fn only_a_refused_credential_puts_the_password_in_question() {
            for error in [
                VfsError::NotConnected,
                VfsError::HostKey("changed".into()),
                VfsError::Protocol {
                    context: "connecting to box:21".into(),
                    message: "certificate verification failed".into(),
                },
                VfsError::Io {
                    context: "connecting".into(),
                    source: std::io::Error::other("timed out"),
                },
            ] {
                assert!(
                    !offer_to_forget(&error, true),
                    "a saved password must survive {error:?}"
                );
            }
        }
    }

    mod reconnecting {
        use super::*;
        use crate::connection::{AuthMethod, Protocol, Target};

        fn bookmark(auth: AuthMethod) -> Bookmark {
            let mut target = Target::new(Protocol::Sftp, "example.invalid");
            target.auth = auth;
            // A name nothing has ever stored a secret under, so the keyring
            // lookup below is a read that cannot find anything -- and this
            // test never writes to the developer's real keyring.
            Bookmark::from_target("lazysync-test-never-stored", &target)
        }

        /// The case auto-reconnect exists for: no secret is needed, so the
        /// reopen can happen without the user knowing it did.
        #[test]
        fn agent_and_key_auth_need_nothing_and_can_reconnect_silently() {
            for auth in [AuthMethod::Agent, AuthMethod::Key] {
                let secret = reconnect_secret(&bookmark(auth))
                    .unwrap_or_else(|e| panic!("{auth:?} should not need a secret: {e}"));
                assert!(secret.is_none(), "{auth:?} asked for one");
            }
        }

        /// And the case it must refuse. A password typed once and
        /// deliberately not stored cannot be replayed, and a password box
        /// appearing from a timer while you were reading something else is
        /// worse than a message saying so.
        #[test]
        fn a_password_that_was_never_stored_is_refused_with_a_reason() {
            let error = reconnect_secret(&bookmark(AuthMethod::Password))
                .expect_err("there is no secret to be had");

            assert!(error.contains("keyring"), "{error:?}");
            assert!(
                error.contains("lazysync-test-never-stored"),
                "the message should name the connection: {error:?}"
            );
        }
    }

    /// One marked file names itself. This is the common case -- you mark the
    /// thing you just edited -- and "the trees already match" was both
    /// plural and a claim about files that were never examined.
    #[test]
    fn one_marked_item_is_named() {
        let message = nothing_to_do(
            SyncMode::Push,
            &["about-us.php".to_string()],
            Method::SizeMtime,
            &config_with(CompareMethod::SizeMtime),
        );
        assert_eq!(message, "about-us.php is already in sync");
    }

    #[test]
    fn several_marked_items_are_counted() {
        let names = [
            "a.php".to_string(),
            "b.php".to_string(),
            "c.php".to_string(),
        ];
        let message = nothing_to_do(
            SyncMode::Push,
            &names,
            Method::SizeMtime,
            &config_with(CompareMethod::SizeMtime),
        );
        assert_eq!(message, "all 3 marked items are already in sync");
    }

    /// Nothing marked is a statement about the whole directory, and may say
    /// so.
    #[test]
    fn an_unscoped_plan_still_talks_about_the_trees() {
        let message = nothing_to_do(
            SyncMode::Push,
            &[],
            Method::SizeMtime,
            &config_with(CompareMethod::SizeMtime),
        );
        assert_eq!(message, "nothing to push -- the trees already match");
    }

    /// The case that prompted all of this. Over FTP the comparison degrades
    /// to size alone, so an edit that leaves the byte count unchanged is
    /// invisible -- and saying "already in sync" without mentioning that is
    /// the application sounding certain about something it did not check.
    #[test]
    fn a_degraded_comparison_says_what_it_actually_compared() {
        let message = nothing_to_do(
            SyncMode::Push,
            &["about-us.php".to_string()],
            Method::SizeOnly,
            &config_with(CompareMethod::SizeMtime),
        );
        assert_eq!(
            message,
            "about-us.php is already in sync -- compared by size only"
        );
    }

    /// But a comparison that did what was asked does not editorialise. A
    /// caveat printed every time is a caveat nobody reads.
    #[test]
    fn an_undegraded_comparison_adds_no_caveat() {
        let message = nothing_to_do(
            SyncMode::Push,
            &["x".to_string()],
            Method::SizeOnly,
            &config_with(CompareMethod::SizeOnly),
        );
        assert_eq!(message, "x is already in sync");
    }
}
