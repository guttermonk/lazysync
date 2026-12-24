//! One side of the browser.
//!
//! **A listing over a network does not happen on the thread that draws.** A
//! directory listing is the one routine operation that can take an unbounded
//! amount of time: it opens a second connection, and a server is free to
//! accept that connection and then say nothing at all. Called inline, that is
//! an application that stops repainting, stops reading the keyboard, and
//! cannot even be quit -- which is exactly what it did.
//!
//! So a pane with a live session *lends its backend out*: [`Pane::begin_reload`]
//! moves the `Box<dyn Vfs>` onto a worker thread, leaves a [`Parked`]
//! stand-in behind so the pane can still say where it is, and the main loop
//! goes on drawing until [`Pane::collect_reload`] takes the backend back. A
//! local pane does none of this -- `read_dir` cannot hang on a network, and a
//! thread per keystroke to save nothing is a bad trade.
//!
//! The lending is why the main loop accepts nothing but quitting while a
//! listing is out: the backend is genuinely elsewhere, and `Parked` answers
//! every request for it with an error rather than pretending. The window is
//! bounded by `config::Connection::timeout_secs`, after which the listing
//! comes back as a failure instead of never coming back at all.
//!
//! [`Pane::lend`] is the same mechanism for the other long operation:
//! planning a sync, which needs *both* panes' backends and walks both trees.
//! It came later and for the same reported symptom -- a frozen application
//! and a server taking its time -- which is the argument for one way of
//! getting a backend onto a worker thread rather than two.

use std::{
    collections::HashSet,
    path::{Path, PathBuf},
    sync::mpsc,
    thread,
    time::{Duration, Instant},
};

use crate::{
    config::{Config, SortKey, SortSpec},
    vfs::{Capabilities, Entry, Naming, ReadHandle, Vfs, VfsError, WriteHandle, WriteMetadata},
};

/// What a pane is currently showing.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PaneState {
    /// A real directory listing.
    Listed,
    /// A listing is out at the server and has not come back yet.
    ///
    /// Only a pane with a session is ever in this state, and only while the
    /// main loop is pumping it.
    Listing,
    /// Synchronized browsing followed the other pane to a path that does not
    /// exist here.
    ///
    /// The pane keeps the virtual path it is standing on, which is the whole
    /// point: when the leader navigates back up, the virtual path shortens
    /// until it names a directory that does exist and the panes re-couple.
    /// Holding a real path instead is what makes termscp's version desync for
    /// good.
    Ghost,
    /// The listing failed for a reason worth reporting.
    Failed(String),
}

/// A reload that has been asked for and not yet started.
///
/// Reloads are requested from deep inside `App` -- after a delete, after a
/// rename, after a transfer -- where there is no terminal to draw with and no
/// way to wait for anything. So the request is recorded and the main loop
/// performs it, the same way an edit request is handed over.
#[derive(Debug, Default)]
struct Reload {
    /// An entry to put the cursor on once the listing lands.
    ///
    /// The point of doing this *after* rather than before: the thing you just
    /// created or renamed is not in the listing on screen, so selecting it by
    /// name has to wait for the listing that has it.
    select: Option<String>,
}

/// What a worker sends home: the backend it borrowed, and what it found.
type Listed = (Box<dyn Vfs>, Result<Vec<Entry>, VfsError>);

/// A listing out on a worker thread, with the backend it took with it.
struct Inflight {
    /// The backend coming home, and what it found.
    answer: mpsc::Receiver<Listed>,
    /// What is being listed, for the line that says so on screen.
    path: PathBuf,
    select: Option<String>,
    since: Instant,
}

/// One side of the dual-pane browser.
pub struct Pane {
    pub vfs: Box<dyn Vfs>,
    /// The deepest real directory this pane has listed.
    cwd: PathBuf,
    /// Where the pane is pretending to be, when that is not a real directory.
    ghost: Option<PathBuf>,
    pub state: PaneState,

    /// Everything the backend returned, before filtering or sorting.
    all: Vec<Entry>,
    /// What is on screen, in display order.
    view: Vec<Entry>,

    cursor: usize,
    /// First visible row, tracked here rather than in the widget so that
    /// scrolling survives a re-render.
    pub scroll: usize,

    /// Marked entries, by name within the current directory.
    marks: HashSet<String>,

    /// A reload asked for but not yet started.
    pending: Option<Reload>,
    /// A listing the worker thread still has.
    inflight: Option<Inflight>,

    /// The anchor synchronized browsing measures relative paths from.
    pub sync_root: PathBuf,

    pub show_hidden: bool,
    pub sort: SortSpec,
    pub dirs_first: bool,
    /// Last search query, for `n`/`N`.
    pub search: Option<String>,
}

impl Pane {
    /// Open `vfs` at `start`, listing it immediately.
    pub fn new(mut vfs: Box<dyn Vfs>, start: PathBuf, config: &Config) -> Self {
        // An unreadable start directory should not be fatal: fall back to the
        // root, which every backend has, rather than refusing to open.
        let cwd = if vfs.is_dir(&start) {
            start
        } else {
            tracing::warn!("{} is not a directory, starting at root", start.display());
            vfs.root()
        };

        let mut pane = Self {
            vfs,
            sync_root: cwd.clone(),
            cwd,
            ghost: None,
            state: PaneState::Listed,
            all: Vec::new(),
            view: Vec::new(),
            cursor: 0,
            scroll: 0,
            marks: HashSet::new(),
            pending: None,
            inflight: None,
            show_hidden: config.show_hidden,
            sort: config.sort,
            dirs_first: config.dirs_first,
            search: None,
        };
        pane.reload();
        pane
    }

    // ── Where we are ─────────────────────────────────────────────────────

    /// The path shown in the pane title: the ghost path when ghosted.
    pub fn path(&self) -> &Path {
        self.ghost.as_deref().unwrap_or(&self.cwd)
    }

    /// The last real directory, regardless of ghosting.
    pub fn real_path(&self) -> &Path {
        &self.cwd
    }

    pub const fn is_ghost(&self) -> bool {
        self.ghost.is_some()
    }

    /// This pane's position relative to its synchronized-browsing anchor.
    ///
    /// `None` when the pane has navigated outside its anchor, which is what
    /// re-anchors synchronized browsing rather than producing nonsense
    /// relative paths full of `..`.
    pub fn relative_to_sync_root(&self) -> Option<PathBuf> {
        self.path()
            .strip_prefix(&self.sync_root)
            .ok()
            .map(Path::to_path_buf)
    }

    /// Re-anchor synchronized browsing here.
    pub fn reanchor(&mut self) {
        self.sync_root = self.path().to_path_buf();
    }

    // ── Listing ──────────────────────────────────────────────────────────

    /// Re-read the current directory, here and now.
    ///
    /// **Blocks for as long as the backend takes.** Safe at startup, where
    /// there is no screen to freeze yet, and safe on a backend with no
    /// session. Everything else should ask for a reload and let the main loop
    /// run it -- see [`Self::request_reload`].
    pub fn reload(&mut self) {
        if self.ghost.is_some() {
            // Nothing to read; a ghost pane deliberately shows an empty view.
            self.all.clear();
            self.rebuild_view();
            return;
        }

        let found = self.vfs.list(&self.cwd);
        self.take_listing(found);
    }

    /// Ask for a reload, to be performed by the main loop.
    ///
    /// Two of these before either runs is one reload: re-reading a directory
    /// twice in a row shows the same thing the second time, and over a
    /// network the second round trip is not free.
    pub fn request_reload(&mut self) {
        self.request(Reload::default());
    }

    /// Ask for a reload that puts the cursor on `name` afterwards.
    ///
    /// For the file operations: the file you just created or renamed should
    /// be the one selected, and it cannot be selected until the listing that
    /// contains it has arrived.
    pub fn request_reload_selecting(&mut self, name: &str) {
        self.request(Reload {
            select: Some(name.to_string()),
        });
    }

    fn request(&mut self, reload: Reload) {
        if self.lists_inline() {
            self.reload_now(reload.select.as_deref());
            return;
        }

        match &mut self.pending {
            // The later selection wins: it names the entry from whatever
            // happened most recently, which is the one the user just acted on.
            Some(existing) => {
                if reload.select.is_some() {
                    existing.select = reload.select;
                }
            }
            None => self.pending = Some(reload),
        }
    }

    /// Whether a reload is waiting to be started.
    pub const fn reload_pending(&self) -> bool {
        self.pending.is_some()
    }

    /// Whether a reload can simply be performed where it is asked for.
    ///
    /// A ghost pane has nothing to read at all. A backend with no session is
    /// the local filesystem or an rclone subprocess: the first cannot block
    /// on a network, and the second is rclone's own process to give up on
    /// rather than a socket lazysync is holding open. Deferring either would
    /// cost a frame and buy nothing, and it would break the guarantee that a
    /// local pane is current the moment it is told to reload.
    fn lists_inline(&self) -> bool {
        self.ghost.is_some() || !self.vfs.has_session()
    }

    fn reload_now(&mut self, select: Option<&str>) {
        self.reload();
        if let Some(name) = select {
            self.select_name(name);
        }
    }

    /// Whether the backend is away on a worker thread.
    pub const fn is_listing(&self) -> bool {
        self.inflight.is_some()
    }

    /// What is being listed and for how long, for the line that says so.
    pub fn listing_progress(&self) -> Option<(&Path, Duration)> {
        self.inflight
            .as_ref()
            .map(|flight| (flight.path.as_path(), flight.since.elapsed()))
    }

    /// Start the pending reload.
    ///
    /// A pane with a live session hands its backend to a worker thread and
    /// leaves a [`Parked`] stand-in in its place; the caller must then pump
    /// [`Self::collect_reload`] until the backend is back. Anything else --
    /// a ghost pane with nothing to read, or a backend with no session that
    /// cannot block on a network -- is listed on the spot, because a thread
    /// and a frame of latency to save nothing is a bad trade.
    ///
    /// **Only the main loop should call this**, and only where nothing else
    /// is part-way through using the pane: for as long as the listing is out,
    /// every operation on this pane's backend fails.
    pub fn begin_reload(&mut self) {
        let Some(reload) = self.pending.take() else {
            return;
        };

        // Defensive: `request` already lists these inline, but the backend
        // could have been swapped by a reconnect in between.
        if self.lists_inline() {
            self.reload_now(reload.select.as_deref());
            return;
        }

        // Where the cursor is, before the rows it names go. `rebuild_view`
        // restores a selection by name and cannot do that from a view that has
        // been emptied, so without this a plain refresh of a remote pane would
        // throw the cursor back to the top. An explicit request wins: it names
        // the entry that whatever just happened was about.
        let select = reload
            .select
            .or_else(|| self.selected().map(|entry| entry.name.clone()));

        // The rows on screen describe a directory this pane has already left,
        // or a state of it that is being re-read. Either way they must go: a
        // keystroke that landed on one would act on a path the pane is no
        // longer standing on.
        self.all.clear();
        self.rebuild_view();

        let (answer, receiver) = mpsc::channel();
        let path = self.cwd.clone();
        let listing = path.clone();

        let parked = Parked::standing_in_for(self.vfs.as_ref(), "reading a directory listing");
        let mut vfs = std::mem::replace(&mut self.vfs, Box::new(parked));

        // Detached rather than joined, which is the entire point: nothing
        // waits for it. If the receiving end has gone -- lazysync is quitting,
        // or the pane was rebuilt under it -- the send fails and the thread
        // drops the backend, closing a session nobody is listening to, which
        // is the right end for it.
        thread::spawn(move || {
            let found = vfs.list(&listing);
            let _ = answer.send((vfs, found));
        });

        self.state = PaneState::Listing;
        self.inflight = Some(Inflight {
            answer: receiver,
            path,
            select,
            since: Instant::now(),
        });
    }

    /// Hand the backend to somebody else for a while.
    ///
    /// The same lending [`Self::begin_reload`] does, for the other long
    /// operation a pane's backend is needed for: planning a sync walks both
    /// trees, and on a remote that is a round trip per directory. It runs on
    /// a worker thread for exactly the reason a listing does -- so the loop
    /// underneath keeps drawing and `q` keeps working -- and this is how the
    /// backend gets there.
    ///
    /// Unlike a reload, the rows stay: the pane is still standing on the
    /// directory it was, nothing about it is being re-read, and clearing the
    /// listing would blank both panes for the length of the plan. What the
    /// user is looking at remains true.
    ///
    /// **Only the main loop should call this**, and it must pair with
    /// [`Self::take_back`]: until then every operation on this pane's backend
    /// fails, and the loop is expected to accept nothing that would try one.
    pub fn lend(&mut self, doing: &'static str) -> Box<dyn Vfs> {
        let parked = Parked::standing_in_for(self.vfs.as_ref(), doing);
        std::mem::replace(&mut self.vfs, Box::new(parked))
    }

    /// Put a lent backend back.
    pub fn take_back(&mut self, vfs: Box<dyn Vfs>) {
        self.vfs = vfs;
    }

    /// Take the backend back if the listing has landed.
    ///
    /// `true` once the pane is whole again, however the listing ended; the
    /// caller keeps drawing while it is `false`.
    pub fn collect_reload(&mut self) -> bool {
        let Some(flight) = self.inflight.take() else {
            return true;
        };

        match flight.answer.try_recv() {
            Ok((vfs, found)) => {
                self.vfs = vfs;
                self.take_listing(found);
                if let Some(name) = &flight.select {
                    self.select_name(name);
                }
                true
            }
            Err(mpsc::TryRecvError::Empty) => {
                self.inflight = Some(flight);
                false
            }
            // The worker dropped its end without sending, which takes a panic
            // inside the backend. The backend is gone with it, so the pane is
            // left holding the stand-in: say so rather than wait for a message
            // that is not coming, and let a reconnect be the way out.
            Err(mpsc::TryRecvError::Disconnected) => {
                self.all.clear();
                self.state = PaneState::Failed(format!(
                    "listing {} did not come back; reconnect to use this pane",
                    flight.path.display()
                ));
                self.rebuild_view();
                true
            }
        }
    }

    /// Say that this pane cannot be used, and why.
    ///
    /// For the cases where the backend is gone and there is nothing to put
    /// back: a worker that died, or a walk abandoned with a reconnect that
    /// did not succeed. A pane left holding a [`Parked`] instead would answer
    /// every key with "the connection is away", for ever, about a connection
    /// nobody is waiting for any more.
    pub fn fail(&mut self, why: String) {
        self.all.clear();
        self.state = PaneState::Failed(why);
        self.rebuild_view();
    }

    /// Put a finished listing on screen, however it turned out.
    fn take_listing(&mut self, found: Result<Vec<Entry>, VfsError>) {
        match found {
            Ok(entries) => {
                self.all = entries;
                self.state = PaneState::Listed;
            }
            Err(e) => {
                self.all.clear();
                self.state = PaneState::Failed(e.to_string());
            }
        }
        self.rebuild_view();
    }

    /// Re-apply filtering and sorting, keeping the cursor on the same entry
    /// where possible.
    ///
    /// Preserving the selection by *name* rather than by index is what stops
    /// toggling dotfiles or changing the sort key from moving the cursor onto
    /// an unrelated file -- which, with a delete binding one keystroke away,
    /// matters more than the convenience.
    pub fn rebuild_view(&mut self) {
        let selected_name = self.selected().map(|e| e.name.clone());

        self.view = super::sort::filter(&self.all, self.show_hidden);
        super::sort::sort(&mut self.view, self.sort, self.dirs_first);

        self.cursor = selected_name
            .and_then(|name| self.view.iter().position(|e| e.name == name))
            .unwrap_or(0);
        self.clamp_cursor();
    }

    pub fn entries(&self) -> &[Entry] {
        &self.view
    }

    pub fn len(&self) -> usize {
        self.view.len()
    }

    pub fn is_empty(&self) -> bool {
        self.view.is_empty()
    }

    pub fn selected(&self) -> Option<&Entry> {
        self.view.get(self.cursor)
    }

    pub const fn cursor(&self) -> usize {
        self.cursor
    }

    // ── Navigation ───────────────────────────────────────────────────────

    /// Go to a real directory, clearing any ghost state.
    ///
    /// The listing it needs is *requested*, not waited for: over a network
    /// this is the call that used to stop the application dead. A pane whose
    /// backend has a session is therefore briefly in [`PaneState::Listing`]
    /// with no entries, which callers that want to act on the new contents
    /// have to allow for -- see [`Self::parent`], which asks for its cursor
    /// placement to happen afterwards rather than doing it now.
    pub fn navigate_to(&mut self, path: PathBuf) {
        self.go_to(path, None);
    }

    /// Go somewhere, naming what the cursor should land on when it is listed.
    fn go_to(&mut self, path: PathBuf, select: Option<&str>) {
        self.cwd = path;
        self.ghost = None;
        self.marks.clear();
        self.cursor = 0;
        self.scroll = 0;

        match select {
            Some(name) => self.request_reload_selecting(name),
            None => self.request_reload(),
        }
    }

    /// Stand on a path that does not exist on this side.
    pub fn ghost_at(&mut self, path: PathBuf) {
        self.ghost = Some(path);
        self.state = PaneState::Ghost;
        self.marks.clear();
        self.cursor = 0;
        self.scroll = 0;
        self.all.clear();
        self.rebuild_view();
    }

    /// Enter the selected entry, if it is a directory.
    ///
    /// Returns the path entered, which synchronized browsing uses to move the
    /// other pane.
    pub fn enter_selected(&mut self) -> Option<PathBuf> {
        let entry = self.selected()?;
        if !entry.is_dir_like() {
            return None;
        }
        let target = self.path().join(&entry.name);
        self.navigate_to(target.clone());
        Some(target)
    }

    /// Go up one level. Returns the new path, or `None` at the root.
    pub fn parent(&mut self) -> Option<PathBuf> {
        let current = self.path().to_path_buf();
        let parent = current.parent()?.to_path_buf();
        if parent == current {
            return None;
        }

        // The cursor lands on the directory we came out of, the way every
        // file manager does -- without it, `h` then `l` does not return you
        // where you were. Named as part of the navigation rather than set
        // afterwards, because over a network the listing that has the name in
        // it has not arrived yet.
        self.go_to(
            parent.clone(),
            current.file_name().and_then(|name| name.to_str()),
        );

        Some(parent)
    }

    // ── Cursor ───────────────────────────────────────────────────────────

    pub fn move_cursor(&mut self, delta: isize) {
        if self.view.is_empty() {
            self.cursor = 0;
            return;
        }
        let last = self.view.len() - 1;
        // Saturating rather than wrapping: holding `j` should stop at the end
        // rather than jump back to the top.
        self.cursor = self.cursor.saturating_add_signed(delta).min(last);
    }

    /// Put the cursor on a particular entry, clamped to what is there.
    ///
    /// The absolute form of [`Self::move_cursor`], for a click: the mouse
    /// names the row it landed on rather than a distance from the last one.
    pub fn set_cursor(&mut self, index: usize) {
        self.cursor = index.min(self.view.len().saturating_sub(1));
    }

    /// Swap the backend, keeping everything else.
    ///
    /// For a reconnect: the session died and a new one has been opened to
    /// the same place, so the directory, the cursor, the marks and the sync
    /// anchor are all still what the user left them as. Rebuilding the pane
    /// would reset every one of those, which is a visible lurch in return
    /// for nothing -- and a reconnect the user did not ask for has no
    /// business moving their cursor.
    ///
    /// The caller reloads; this does not, because the caller is better
    /// placed to report what a failed listing means.
    pub fn replace_vfs(&mut self, vfs: Box<dyn Vfs>) {
        self.vfs = vfs;

        // Anything a previous backend was still listing belongs to a session
        // that no longer exists. Letting it land would install the dead
        // connection over the live one.
        self.inflight = None;
    }

    /// Put the cursor on the entry called `name`, if it is in the listing.
    ///
    /// For the file operations: after creating or renaming something, the
    /// thing you just made should be what is selected. Sorting means its
    /// index is not predictable, so it is found by name rather than guessed.
    /// A name that is not there leaves the cursor alone -- the entry may be
    /// hidden by the dotfile filter, and jumping somewhere arbitrary would be
    /// worse than not moving.
    pub fn select_name(&mut self, name: &str) {
        if let Some(index) = self.view.iter().position(|entry| entry.name == name) {
            self.cursor = index;
        }
    }

    pub fn cursor_to_top(&mut self) {
        self.cursor = 0;
    }

    pub fn cursor_to_bottom(&mut self) {
        self.cursor = self.view.len().saturating_sub(1);
    }

    fn clamp_cursor(&mut self) {
        self.cursor = self.cursor.min(self.view.len().saturating_sub(1));
    }

    // ── Marks ────────────────────────────────────────────────────────────

    pub fn is_marked(&self, name: &str) -> bool {
        self.marks.contains(name)
    }

    pub fn marks(&self) -> &HashSet<String> {
        &self.marks
    }

    /// Mark or unmark the selected entry, then step down -- so a run of
    /// entries can be marked by holding one key.
    pub fn toggle_mark(&mut self) {
        let Some(name) = self.selected().map(|e| e.name.clone()) else {
            return;
        };
        if !self.marks.remove(&name) {
            self.marks.insert(name);
        }
        self.move_cursor(1);
    }

    pub fn mark_all(&mut self) {
        self.marks = self.view.iter().map(|e| e.name.clone()).collect();
    }

    pub fn clear_marks(&mut self) {
        self.marks.clear();
    }

    pub fn invert_marks(&mut self) {
        self.marks = self
            .view
            .iter()
            .filter(|e| !self.marks.contains(&e.name))
            .map(|e| e.name.clone())
            .collect();
    }

    // ── View options ─────────────────────────────────────────────────────

    pub fn toggle_hidden(&mut self) {
        self.show_hidden = !self.show_hidden;
        self.rebuild_view();
    }

    pub fn cycle_sort(&mut self) {
        self.sort.key = self.sort.key.next();
        self.rebuild_view();
    }

    pub fn reverse_sort(&mut self) {
        self.sort.reverse = !self.sort.reverse;
        self.rebuild_view();
    }

    pub fn sort_key(&self) -> SortKey {
        self.sort.key
    }

    // ── Search ───────────────────────────────────────────────────────────

    /// Move to the next entry whose name contains `query`, case-insensitively.
    ///
    /// Wraps, and returns false when nothing matches so the caller can say so
    /// rather than leaving the cursor sitting still with no explanation.
    pub fn search_from(&mut self, query: &str, forward: bool, skip_current: bool) -> bool {
        if self.view.is_empty() || query.is_empty() {
            return false;
        }

        let needle = query.to_lowercase();
        let count = self.view.len();
        let start = usize::from(skip_current);

        for step in start..=count {
            let index = if forward {
                (self.cursor + step) % count
            } else {
                (self.cursor + count - (step % count)) % count
            };
            if self.view[index].name.to_lowercase().contains(&needle) {
                self.cursor = index;
                return true;
            }
        }
        false
    }

    /// The error from the last failed listing, if any.
    pub fn error(&self) -> Option<&str> {
        match &self.state {
            PaneState::Failed(message) => Some(message),
            _ => None,
        }
    }

    /// Whether a path exists as a directory on this side.
    pub fn has_dir(&mut self, path: &Path) -> bool {
        self.vfs.is_dir(path)
    }

    /// Create a directory, for `on_missing = "create"`.
    pub fn create_dir(&mut self, path: &Path) -> Result<(), VfsError> {
        self.vfs.create_dir(path)
    }
}

/// The backend's seat while the backend itself is out listing.
///
/// A pane cannot simply be without a backend for the duration: it has to go
/// on drawing, and drawing asks what scheme it is, how to write its path out
/// and whether the thing has permission bits. None of those need the
/// connection -- they are facts about *where* it is connected -- so they are
/// copied in here and answered from the copy.
///
/// Everything that would need the actual connection fails instead. That is
/// the honest answer rather than a defensive one: the connection is on
/// another thread, and the main loop accepts nothing but quitting until it is
/// back, so a real operation reaching this is a bug in the pumping rather
/// than something a user can provoke.
pub struct Parked {
    scheme: String,
    naming: Naming,
    capabilities: Capabilities,
    has_session: bool,
    root: PathBuf,
    /// What it is away doing, for the refusal. Two things lend a backend out
    /// now -- a listing and a plan -- and a message naming the wrong one is
    /// a message that sends somebody looking in the wrong place.
    doing: &'static str,
}

impl Parked {
    /// Copy the facts a pane needs off the backend being lent out.
    fn standing_in_for(vfs: &dyn Vfs, doing: &'static str) -> Self {
        Self {
            scheme: vfs.scheme().to_string(),
            naming: vfs.naming(),
            capabilities: vfs.capabilities(),
            has_session: vfs.has_session(),
            root: vfs.root(),
            doing,
        }
    }

    /// The refusal every operation gets.
    fn busy<T>(&self, doing: String) -> Result<T, VfsError> {
        Err(VfsError::Protocol {
            context: doing,
            message: format!("the connection is away {}", self.doing),
        })
    }
}

impl Vfs for Parked {
    fn scheme(&self) -> &str {
        &self.scheme
    }

    fn naming(&self) -> Naming {
        self.naming.clone()
    }

    fn capabilities(&self) -> Capabilities {
        self.capabilities
    }

    /// The real answer, not `false`: the session exists, it is merely
    /// elsewhere. A pane that reported otherwise would be taken for a local
    /// one, which is a question asked in several places by exactly this.
    fn has_session(&self) -> bool {
        self.has_session
    }

    fn keepalive(&mut self, path: &Path) -> Result<(), VfsError> {
        // Not an error: a connection in the middle of a listing has just
        // proved it is alive, and reporting a failure here would have the
        // application try to reconnect a session that is working.
        let _ = path;
        Ok(())
    }

    fn list(&mut self, path: &Path) -> Result<Vec<Entry>, VfsError> {
        self.busy(format!("listing {}", path.display()))
    }

    /// `false`, because the signature has nowhere to put a reason. Nothing
    /// should be asking: synchronized browsing runs between keystrokes, and
    /// no keystroke is accepted while a listing is out.
    fn is_dir(&mut self, path: &Path) -> bool {
        tracing::warn!(
            "asked whether {} is a directory while parked",
            path.display()
        );
        false
    }

    fn create_dir(&mut self, path: &Path) -> Result<(), VfsError> {
        self.busy(format!("creating {}", path.display()))
    }

    fn stat(&mut self, path: &Path) -> Result<Entry, VfsError> {
        self.busy(format!("reading {}", path.display()))
    }

    fn read_into(
        &mut self,
        path: &Path,
        dest: &mut (dyn std::io::Write + Send),
    ) -> Result<u64, VfsError> {
        let _ = dest;
        self.busy(format!("reading {}", path.display()))
    }

    fn open_read(&mut self, path: &Path, offset: u64) -> Result<Box<dyn ReadHandle>, VfsError> {
        let _ = offset;
        self.busy(format!("reading {}", path.display()))
    }

    fn open_write(
        &mut self,
        path: &Path,
        metadata: &WriteMetadata,
        append: bool,
    ) -> Result<Box<dyn WriteHandle>, VfsError> {
        let _ = (metadata, append);
        self.busy(format!("writing {}", path.display()))
    }

    fn write_from(
        &mut self,
        path: &Path,
        metadata: &WriteMetadata,
        src: &mut (dyn std::io::Read + Send),
    ) -> Result<u64, VfsError> {
        let _ = (metadata, src);
        self.busy(format!("writing {}", path.display()))
    }

    fn set_times(&mut self, path: &Path, metadata: &WriteMetadata) -> Result<(), VfsError> {
        let _ = metadata;
        self.busy(format!("stamping {}", path.display()))
    }

    fn set_mode(&mut self, path: &Path, mode: u32) -> Result<(), VfsError> {
        let _ = mode;
        self.busy(format!("changing the mode of {}", path.display()))
    }

    fn remove_file(&mut self, path: &Path) -> Result<(), VfsError> {
        self.busy(format!("deleting {}", path.display()))
    }

    fn remove_dir_all(&mut self, path: &Path) -> Result<(), VfsError> {
        self.busy(format!("deleting {}", path.display()))
    }

    fn rename(&mut self, from: &Path, to: &Path) -> Result<(), VfsError> {
        self.busy(format!("renaming {} to {}", from.display(), to.display()))
    }

    /// `None`, which makes delegation unavailable rather than wrong. A plan
    /// cannot be built while a listing is out anyway.
    fn home(&mut self) -> Option<PathBuf> {
        None
    }

    fn root(&self) -> PathBuf {
        self.root.clone()
    }
}

#[cfg(test)]
mod tests {
    use std::{
        fs,
        sync::{Arc, Condvar, Mutex},
    };

    use tempfile::{tempdir, TempDir};

    use super::*;
    use crate::vfs::LocalFs;

    /// A pane over a temporary tree:
    ///
    /// ```text
    /// root/
    ///   .hidden
    ///   alpha.txt
    ///   beta.txt
    ///   sub/
    ///     nested.txt
    /// ```
    fn fixture() -> (TempDir, Pane) {
        let dir = tempdir().unwrap();
        fs::write(dir.path().join(".hidden"), b"").unwrap();
        fs::write(dir.path().join("alpha.txt"), b"a").unwrap();
        fs::write(dir.path().join("beta.txt"), b"bb").unwrap();
        fs::create_dir(dir.path().join("sub")).unwrap();
        fs::write(dir.path().join("sub/nested.txt"), b"n").unwrap();

        let pane = Pane::new(
            Box::new(LocalFs::new()),
            dir.path().to_path_buf(),
            &Config::default(),
        );
        (dir, pane)
    }

    /// A backend that behaves like a remote one: it has a session, and its
    /// listings take exactly as long as the test says they do.
    ///
    /// Wrapping `LocalFs` rather than inventing entries means the listing that
    /// comes back is a real one, so a test can check the pane put it on screen
    /// rather than only that something arrived.
    struct Slow {
        inner: LocalFs,
        /// Held shut until the test lets the listing finish.
        gate: Arc<(Mutex<bool>, Condvar)>,
    }

    impl Slow {
        fn new() -> (Self, Arc<(Mutex<bool>, Condvar)>) {
            let gate = Arc::new((Mutex::new(false), Condvar::new()));
            (
                Self {
                    inner: LocalFs::new(),
                    gate: Arc::clone(&gate),
                },
                gate,
            )
        }

        /// Let a listing that is waiting on the gate through.
        fn release(gate: &Arc<(Mutex<bool>, Condvar)>) {
            let (lock, waiting) = &**gate;
            *lock.lock().unwrap() = true;
            waiting.notify_all();
        }
    }

    impl Vfs for Slow {
        fn scheme(&self) -> &str {
            "slow"
        }
        fn naming(&self) -> Naming {
            Naming::Host("elsewhere".into())
        }
        fn capabilities(&self) -> Capabilities {
            self.inner.capabilities()
        }
        /// The whole point of this backend: it is one that can hang.
        fn has_session(&self) -> bool {
            true
        }
        fn list(&mut self, path: &Path) -> Result<Vec<Entry>, VfsError> {
            let (lock, waiting) = &*self.gate;
            let mut open = lock.lock().unwrap();
            while !*open {
                open = waiting.wait(open).unwrap();
            }
            drop(open);
            self.inner.list(path)
        }
        fn is_dir(&mut self, path: &Path) -> bool {
            self.inner.is_dir(path)
        }
        fn create_dir(&mut self, path: &Path) -> Result<(), VfsError> {
            self.inner.create_dir(path)
        }
        fn stat(&mut self, path: &Path) -> Result<Entry, VfsError> {
            self.inner.stat(path)
        }
        fn read_into(
            &mut self,
            path: &Path,
            dest: &mut (dyn std::io::Write + Send),
        ) -> Result<u64, VfsError> {
            self.inner.read_into(path, dest)
        }
        fn open_read(&mut self, path: &Path, offset: u64) -> Result<Box<dyn ReadHandle>, VfsError> {
            self.inner.open_read(path, offset)
        }
        fn open_write(
            &mut self,
            path: &Path,
            metadata: &WriteMetadata,
            append: bool,
        ) -> Result<Box<dyn WriteHandle>, VfsError> {
            self.inner.open_write(path, metadata, append)
        }
        fn write_from(
            &mut self,
            path: &Path,
            metadata: &WriteMetadata,
            src: &mut (dyn std::io::Read + Send),
        ) -> Result<u64, VfsError> {
            self.inner.write_from(path, metadata, src)
        }
        fn set_times(&mut self, path: &Path, metadata: &WriteMetadata) -> Result<(), VfsError> {
            self.inner.set_times(path, metadata)
        }
        fn set_mode(&mut self, path: &Path, mode: u32) -> Result<(), VfsError> {
            self.inner.set_mode(path, mode)
        }
        fn remove_file(&mut self, path: &Path) -> Result<(), VfsError> {
            self.inner.remove_file(path)
        }
        fn remove_dir_all(&mut self, path: &Path) -> Result<(), VfsError> {
            self.inner.remove_dir_all(path)
        }
        fn rename(&mut self, from: &Path, to: &Path) -> Result<(), VfsError> {
            self.inner.rename(from, to)
        }
        fn home(&mut self) -> Option<PathBuf> {
            self.inner.home()
        }
        fn root(&self) -> PathBuf {
            self.inner.root()
        }
    }

    /// A pane over the same tree as [`fixture`], but behind a backend that has
    /// a session and will not answer until it is let go.
    fn slow_fixture() -> (TempDir, Pane, Arc<(Mutex<bool>, Condvar)>) {
        let dir = tempdir().unwrap();
        fs::write(dir.path().join("alpha.txt"), b"a").unwrap();
        fs::write(dir.path().join("beta.txt"), b"bb").unwrap();
        fs::create_dir(dir.path().join("sub")).unwrap();

        let (slow, gate) = Slow::new();

        // Open while the gate is shut, then let the first listing -- the one
        // `Pane::new` performs inline, before there is a screen to freeze --
        // through, so the pane starts in a known state.
        Slow::release(&gate);
        let pane = Pane::new(Box::new(slow), dir.path().to_path_buf(), &Config::default());
        *gate.0.lock().unwrap() = false;

        (dir, pane, gate)
    }

    /// The bug this whole arrangement exists for: navigating a remote pane
    /// used to call into the backend inline, so a server that stopped talking
    /// stopped the application -- no repaint, no keyboard, no way to quit.
    ///
    /// What is pinned is that the navigation *returns* while the listing is
    /// still out. If this ever blocks again, the test hangs rather than
    /// failing, which is exactly what the application did.
    #[test]
    fn navigating_a_pane_with_a_session_returns_before_the_listing_does() {
        let (dir, mut pane, gate) = slow_fixture();

        pane.navigate_to(dir.path().join("sub"));

        // Requested, not started: nothing reaches a server from inside a
        // keystroke. The main loop starts it, between keystrokes, where no
        // operation is part-way through using the pane.
        assert!(pane.reload_pending());
        assert!(!pane.is_listing());

        pane.begin_reload();
        assert!(pane.is_listing(), "the backend should be out at the server");
        assert_eq!(pane.state, PaneState::Listing);
        assert!(
            !pane.collect_reload(),
            "nothing has come back yet, so the pane is not whole"
        );

        Slow::release(&gate);

        // The worker has to get there; `collect_reload` does not wait, which
        // is the property under test.
        while !pane.collect_reload() {
            std::thread::yield_now();
        }

        assert_eq!(pane.state, PaneState::Listed);
        assert!(!pane.is_listing());
        assert_eq!(pane.path(), dir.path().join("sub"));
    }

    /// While the backend is away, the pane still has to be drawable: the title
    /// asks what scheme it is and how to write its path out on every frame.
    #[test]
    fn a_pane_can_still_name_itself_while_its_backend_is_away() {
        let (dir, mut pane, gate) = slow_fixture();

        pane.navigate_to(dir.path().join("sub"));
        pane.begin_reload();

        assert_eq!(pane.vfs.scheme(), "slow");
        assert_eq!(
            pane.vfs.display_path(Path::new("/srv/www")),
            "elsewhere:/srv/www"
        );
        assert!(
            pane.vfs.has_session(),
            "the session exists, it is elsewhere"
        );

        Slow::release(&gate);
    }

    /// And it has to refuse the work it cannot do, rather than answer for a
    /// connection it does not have.
    #[test]
    fn a_parked_backend_refuses_the_work_that_needs_the_connection() {
        let (dir, mut pane, gate) = slow_fixture();

        pane.navigate_to(dir.path().join("sub"));
        pane.begin_reload();

        let refused = pane.vfs.stat(Path::new("/srv/www/index.html"));
        assert!(
            matches!(refused, Err(VfsError::Protocol { .. })),
            "a parked backend must not answer for a connection it has lent out"
        );

        // Not an error: a connection part-way through a listing has just
        // proved it is alive, and a failure here would start a reconnect.
        assert!(pane.vfs.keepalive(Path::new("/")).is_ok());

        Slow::release(&gate);
    }

    /// Leaving a directory puts the cursor on the one you came out of. Over a
    /// network the listing that contains its name has not arrived yet, so the
    /// placement has to survive being deferred.
    #[test]
    fn the_cursor_lands_on_the_entry_a_deferred_reload_was_asked_to_select() {
        let (dir, mut pane, gate) = slow_fixture();

        // Into `sub`, then back out, both over the slow backend.
        pane.navigate_to(dir.path().join("sub"));
        pane.begin_reload();
        Slow::release(&gate);
        while !pane.collect_reload() {
            std::thread::yield_now();
        }

        *gate.0.lock().unwrap() = false;
        pane.parent().expect("sub has a parent");
        pane.begin_reload();
        assert!(pane.is_listing());

        Slow::release(&gate);
        while !pane.collect_reload() {
            std::thread::yield_now();
        }

        assert_eq!(
            pane.selected().map(|entry| entry.name.as_str()),
            Some("sub"),
            "`h` then `l` has to put you back where you were"
        );
    }

    /// A local pane keeps the old guarantee: told to reload, it has reloaded.
    /// Deferring it would cost a frame and buy nothing, and several callers
    /// read the listing straight afterwards.
    #[test]
    fn a_pane_without_a_session_lists_where_it_is_asked_to() {
        let (dir, mut pane) = fixture();

        fs::write(dir.path().join("gamma.txt"), b"g").unwrap();
        pane.request_reload();

        assert!(!pane.is_listing(), "a local listing needs no worker thread");
        assert!(!pane.reload_pending());
        assert!(pane.entries().iter().any(|entry| entry.name == "gamma.txt"));
    }

    /// Two reloads asked for before either runs are one listing. Over a
    /// network the second round trip would show what the first one did.
    #[test]
    fn reloads_asked_for_twice_are_collapsed_into_one() {
        let (dir, mut pane, gate) = slow_fixture();

        pane.navigate_to(dir.path().join("sub"));
        pane.begin_reload();
        Slow::release(&gate);
        while !pane.collect_reload() {
            std::thread::yield_now();
        }
        *gate.0.lock().unwrap() = false;

        pane.request_reload();
        pane.request_reload_selecting("alpha.txt");
        pane.request_reload();

        assert!(pane.reload_pending());
        pane.begin_reload();
        assert!(pane.is_listing());

        // One listing went out, so one answer comes back and the pane is whole
        // again -- a second would leave `inflight` set.
        Slow::release(&gate);
        while !pane.collect_reload() {
            std::thread::yield_now();
        }
        assert!(!pane.is_listing());
        assert!(!pane.reload_pending());
    }

    #[test]
    fn lists_the_starting_directory_with_dotfiles_hidden() {
        let (_dir, pane) = fixture();
        let names: Vec<_> = pane.entries().iter().map(|e| e.name.as_str()).collect();
        assert_eq!(names, ["sub", "alpha.txt", "beta.txt"]);
    }

    #[test]
    fn toggling_hidden_keeps_the_cursor_on_the_same_entry() {
        let (_dir, mut pane) = fixture();
        pane.move_cursor(1); // alpha.txt
        assert_eq!(pane.selected().unwrap().name, "alpha.txt");

        pane.toggle_hidden();

        assert_eq!(
            pane.selected().unwrap().name,
            "alpha.txt",
            "showing dotfiles must not slide the cursor onto another file"
        );
        assert_eq!(pane.len(), 4);
    }

    #[test]
    fn changing_the_sort_key_keeps_the_cursor_on_the_same_entry() {
        let (_dir, mut pane) = fixture();
        pane.move_cursor(2); // beta.txt
        assert_eq!(pane.selected().unwrap().name, "beta.txt");

        pane.cycle_sort();

        assert_eq!(pane.selected().unwrap().name, "beta.txt");
    }

    #[test]
    fn entering_and_leaving_a_directory_restores_the_cursor() {
        let (_dir, mut pane) = fixture();
        assert_eq!(pane.selected().unwrap().name, "sub");

        let entered = pane.enter_selected().unwrap();
        assert!(entered.ends_with("sub"));
        assert_eq!(pane.entries().len(), 1);

        pane.parent().unwrap();
        assert_eq!(
            pane.selected().unwrap().name,
            "sub",
            "going up should select the directory we came out of"
        );
    }

    #[test]
    fn entering_a_file_does_nothing() {
        let (_dir, mut pane) = fixture();
        pane.move_cursor(1); // alpha.txt
        assert!(pane.enter_selected().is_none());
        assert_eq!(pane.selected().unwrap().name, "alpha.txt");
    }

    #[test]
    fn the_cursor_stops_at_the_ends() {
        let (_dir, mut pane) = fixture();
        pane.move_cursor(-5);
        assert_eq!(pane.cursor(), 0);
        pane.move_cursor(99);
        assert_eq!(pane.cursor(), pane.len() - 1);
    }

    #[test]
    fn marking_steps_down_so_a_run_can_be_marked() {
        let (_dir, mut pane) = fixture();
        pane.toggle_mark();
        pane.toggle_mark();

        assert!(pane.is_marked("sub"));
        assert!(pane.is_marked("alpha.txt"));
        assert_eq!(pane.marks().len(), 2);
    }

    #[test]
    fn inverting_marks_selects_the_complement() {
        let (_dir, mut pane) = fixture();
        pane.toggle_mark(); // marks "sub"
        pane.invert_marks();

        assert!(!pane.is_marked("sub"));
        assert!(pane.is_marked("alpha.txt"));
        assert!(pane.is_marked("beta.txt"));
    }

    #[test]
    fn navigating_clears_marks_because_they_name_entries_in_one_directory() {
        let (_dir, mut pane) = fixture();
        pane.mark_all();
        assert!(!pane.marks().is_empty());

        pane.enter_selected();
        assert!(pane.marks().is_empty());
    }

    #[test]
    fn search_wraps_and_reports_failure() {
        let (_dir, mut pane) = fixture();
        assert!(pane.search_from("beta", true, false));
        assert_eq!(pane.selected().unwrap().name, "beta.txt");

        // Wrapping forward from the last entry finds the first match again.
        assert!(pane.search_from("sub", true, true));
        assert_eq!(pane.selected().unwrap().name, "sub");

        assert!(!pane.search_from("nothing-here", true, false));
    }

    #[test]
    fn search_is_case_insensitive() {
        let (_dir, mut pane) = fixture();
        assert!(pane.search_from("ALPHA", true, false));
        assert_eq!(pane.selected().unwrap().name, "alpha.txt");
    }

    /// A ghost pane shows nothing but still knows where it is, which is what
    /// lets synchronized browsing re-couple on the way back up.
    #[test]
    fn a_ghost_pane_keeps_its_virtual_path() {
        let (dir, mut pane) = fixture();
        let missing = dir.path().join("sub/does-not-exist");

        pane.ghost_at(missing.clone());

        assert!(pane.is_ghost());
        assert_eq!(pane.path(), missing);
        assert!(pane.is_empty());
        assert_eq!(pane.state, PaneState::Ghost);
    }

    #[test]
    fn relative_to_sync_root_tracks_descent() {
        let (_dir, mut pane) = fixture();
        assert_eq!(pane.relative_to_sync_root().unwrap(), Path::new(""));

        pane.enter_selected().unwrap();
        assert_eq!(pane.relative_to_sync_root().unwrap(), Path::new("sub"));
    }

    /// Going above the anchor has no relative path; synchronized browsing
    /// re-anchors rather than inventing one.
    #[test]
    fn relative_to_sync_root_is_none_above_the_anchor() {
        let (_dir, mut pane) = fixture();
        pane.parent().unwrap();
        assert!(pane.relative_to_sync_root().is_none());
    }

    #[test]
    fn an_unreadable_start_directory_falls_back_to_the_root() {
        let pane = Pane::new(
            Box::new(LocalFs::new()),
            PathBuf::from("/definitely/not/here"),
            &Config::default(),
        );
        assert_eq!(pane.real_path(), Path::new("/"));
    }
}
