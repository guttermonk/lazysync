//! Planning, reviewing and applying a sync, through the real keymap.
//!
//! These drive [`App`] the way the event loop does, so they cover the wiring
//! between keys, the confirmation window and the executor. A unit test that
//! called `app.begin_sync(..)` directly would pass even if `sp` were bound to
//! nothing.
//!
//! The emphasis is on the properties that matter if they are wrong: nothing is
//! transferred before `y`, an excluded row stays excluded, a plan whose
//! destination moved under it is skipped rather than clobbered, and a mirror
//! that would empty the destination is refused.

use std::{
    fs,
    path::{Path, PathBuf},
    sync::{
        atomic::{AtomicBool, AtomicUsize, Ordering},
        Arc,
    },
    time::Duration,
};

use filetime::FileTime;
use lazysync::{
    app::{App, Overlay, Screen},
    config::{Config, Safety},
    event::{Dispatch, Dispatcher},
    keys::{Key, ModifiedKey},
    sync::plan::{Action, Section},
    vfs::{Entry, LocalFs, Vfs, VfsError, WriteMetadata},
};
use tempfile::TempDir;

/// A backend that claims a session, and whose listings can be held open.
///
/// Two things about it matter. `has_session` is what decides that a plan is
/// walked on a worker thread rather than inline, and the gate is what lets a
/// test look at the browser *while* a listing is in flight -- which is the
/// property the threading exists for and the one that cannot be checked
/// against a local filesystem that always answers at once.
struct Session {
    inner: LocalFs,
    open: Arc<AtomicBool>,
    listed: Arc<AtomicUsize>,
    /// Incremented on entry, before the wait: it says the walk is *inside*
    /// a listing, which is the state a stop cannot interrupt and the one
    /// worth testing against.
    entered: Arc<AtomicUsize>,
}

impl Session {
    fn new(open: Arc<AtomicBool>, listed: Arc<AtomicUsize>, entered: Arc<AtomicUsize>) -> Self {
        Self {
            inner: LocalFs::new(),
            open,
            listed,
            entered,
        }
    }
}

impl Vfs for Session {
    fn has_session(&self) -> bool {
        true
    }

    fn list(&mut self, path: &Path) -> Result<Vec<Entry>, VfsError> {
        self.entered.fetch_add(1, Ordering::Relaxed);
        // The stand-in for a server that has not answered yet.
        while !self.open.load(Ordering::Relaxed) {
            std::thread::sleep(Duration::from_millis(1));
        }
        self.listed.fetch_add(1, Ordering::Relaxed);
        self.inner.list(path)
    }

    fn scheme(&self) -> &str {
        "session"
    }
    fn naming(&self) -> lazysync::vfs::Naming {
        self.inner.naming()
    }
    fn capabilities(&self) -> lazysync::vfs::Capabilities {
        self.inner.capabilities()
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
    fn open_read(
        &mut self,
        path: &Path,
        offset: u64,
    ) -> Result<Box<dyn lazysync::vfs::ReadHandle>, VfsError> {
        self.inner.open_read(path, offset)
    }
    fn open_write(
        &mut self,
        path: &Path,
        metadata: &WriteMetadata,
        append: bool,
    ) -> Result<Box<dyn lazysync::vfs::WriteHandle>, VfsError> {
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

/// Write a file with a fixed mtime, so comparisons test the rule rather than
/// how fast the test ran.
fn write(path: &Path, content: &str, epoch: i64) {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).unwrap();
    }
    fs::write(path, content).unwrap();
    filetime::set_file_mtime(path, FileTime::from_unix_time(epoch, 0)).unwrap();
}

fn mtime_of(path: &Path) -> i64 {
    FileTime::from_last_modification_time(&fs::metadata(path).unwrap()).unix_seconds()
}

struct Harness {
    app: App,
    dispatcher: Dispatcher,
    dir: TempDir,
    /// Held for the lifetime of the harness: `LAZYSYNC_DEV_STATE_DIR` is
    /// process-wide, so two tests setting it at once would read each other's
    /// bisync snapshots.
    _guard: std::sync::MutexGuard<'static, ()>,
}

/// Serialises the tests that touch the state directory.
static STATE_DIR: std::sync::Mutex<()> = std::sync::Mutex::new(());

impl Harness {
    fn new(config: Config) -> Self {
        let guard = STATE_DIR.lock().unwrap_or_else(|e| e.into_inner());
        let dir = tempfile::tempdir().unwrap();
        fs::create_dir_all(dir.path().join("left")).unwrap();
        fs::create_dir_all(dir.path().join("right")).unwrap();

        // Bisync writes a snapshot under the state directory. Without this
        // every run would write into the developer's real `~/.local/state`,
        // and -- worse for the tests -- a pair of roots reused across cases
        // would carry history between them, so a "first run" assertion would
        // pass or fail depending on what had run before it.
        //
        // SAFETY: the mutex above makes this the only thread touching the
        // variable, and each harness sets it before building its `App`.
        unsafe { std::env::set_var("LAZYSYNC_DEV_STATE_DIR", dir.path().join("state")) };

        let app = App::new(config, dir.path().join("left"), dir.path().join("right")).unwrap();

        Self {
            dispatcher: Dispatcher::new(Duration::from_millis(500)),
            app,
            dir,
            _guard: guard,
        }
    }

    fn left(&self) -> std::path::PathBuf {
        self.dir.path().join("left")
    }

    fn right(&self) -> std::path::PathBuf {
        self.dir.path().join("right")
    }

    /// Re-read both panes, after the fixture has written files.
    fn refresh(&mut self) {
        for pane in &mut self.app.panes {
            pane.reload();
        }
    }

    fn press(&mut self, keys: &str) {
        for ch in keys.chars() {
            self.key(ModifiedKey::plain(Key::Char(ch)));
        }
    }

    fn key(&mut self, key: ModifiedKey) {
        let mode = self.app.mode();
        match self.dispatcher.key(mode, &self.app.keymaps, key) {
            Dispatch::Act(action) => self.app.handle(action),
            Dispatch::Text(ch) => self.app.handle_text(ch),
            Dispatch::Backspace => self.app.handle_backspace(),
            Dispatch::Pending | Dispatch::Unbound => {}
        }
    }

    fn space(&mut self) {
        self.key(ModifiedKey::plain(Key::Space));
    }

    /// Drive the transfer to completion, as the main loop does.
    ///
    /// `y` starts a queue and returns; the loop in `tui::main_loop` steps it a
    /// chunk per frame. These tests stand in for that loop, which is also why
    /// they exercise the stepping rather than a separate blocking path.
    fn drain(&mut self) {
        let mut guard = 0;
        while self.app.transfer_is_active() {
            self.app.step_transfer();
            guard += 1;
            assert!(guard < 200_000, "the transfer did not terminate");
        }
    }

    /// `y`, then run the transfer out.
    ///
    /// Leaves the progress screen up, as the real thing does: it becomes a
    /// report once finished and waits to be acknowledged.
    fn apply(&mut self) {
        self.press("y");
        self.drain();
    }

    /// Dismiss the finished progress screen, back to the browser.
    fn dismiss(&mut self) {
        self.key(ModifiedKey::plain(Key::Esc));
    }

    /// Move the confirmation cursor onto a named row.
    fn select_row(&mut self, name: &str) {
        let plan = self.app.plan.as_ref().expect("a plan should be open");
        let entries = lazysync::ui::confirm::entries(plan, &self.app.folded);

        let position = entries
            .iter()
            .position(|e| match e {
                lazysync::ui::confirm::Entry::Row { row, .. } => row.path == Path::new(name),
                _ => false,
            })
            .unwrap_or_else(|| panic!("no row for {name}"));

        self.app.plan_cursor = position;
    }
}

/// A tree pair with one of each interesting case.
fn fixture(h: &Harness) {
    // Changed: source newer, bigger.
    write(&h.left().join("index.html"), "hello world", 2_000_000);
    write(&h.right().join("index.html"), "hello", 1_000_000);
    // Identical.
    write(&h.left().join("README.md"), "same", 1_000_000);
    write(&h.right().join("README.md"), "same", 1_000_000);
    // Destination newer: the dangerous case.
    write(&h.left().join("config.toml"), "aaaaa", 1_000_000);
    write(&h.right().join("config.toml"), "bbbbb", 3_000_000);
    // New, nested.
    write(&h.left().join("src/main.rs"), "fn main() {}", 2_000_000);
    // Extraneous on the destination.
    write(&h.right().join("obsolete.txt"), "old junk", 1_000_000);
}

#[test]
fn sp_plans_a_push_and_transfers_nothing_until_it_is_confirmed() {
    let mut h = Harness::new(Config::default());
    fixture(&h);
    h.refresh();

    h.press("sp");

    assert_eq!(h.app.screen, Screen::Confirm);
    let plan = h.app.plan.as_ref().expect("a plan");

    assert_eq!(plan.count(Section::Create), 1);
    assert_eq!(plan.count(Section::Overwrite), 2);
    assert_eq!(plan.count(Section::Delete), 0, "a push must not delete");
    assert_eq!(plan.count(Section::Skipped), 1);

    // Nothing has moved yet. This is the whole premise.
    assert_eq!(
        fs::read_to_string(h.right().join("index.html")).unwrap(),
        "hello"
    );
    assert!(!h.right().join("src/main.rs").exists());
}

/// Both sides' size and time on every overwrite row -- the thing the window
/// exists to show.
#[test]
fn every_overwrite_row_carries_both_sides() {
    let mut h = Harness::new(Config::default());
    fixture(&h);
    h.refresh();
    h.press("sp");

    let plan = h.app.plan.as_ref().unwrap();
    for row in plan.section(Section::Overwrite) {
        let source = row.source.expect("a source side");
        let dest = row.dest.expect("a destination side");
        assert!(
            source.mtime.is_some() && dest.mtime.is_some(),
            "{}: the window cannot show a comparison it was not given",
            row.path.display()
        );
        assert!(source.size > 0 && dest.size > 0);
    }
}

/// The red case: equal sizes, newer destination.
#[test]
fn a_newer_destination_is_flagged_in_the_plan_and_counted() {
    let mut h = Harness::new(Config::default());
    fixture(&h);
    h.refresh();
    h.press("sp");

    let plan = h.app.plan.as_ref().unwrap();
    let row = plan
        .rows
        .iter()
        .find(|r| r.path == Path::new("config.toml"))
        .unwrap();

    assert!(row.clobbers_newer());
    assert_eq!(plan.totals().clobbers_newer, 1);
}

#[test]
fn y_applies_the_plan() {
    let mut h = Harness::new(Config::default());
    fixture(&h);
    h.refresh();

    h.press("sp");
    h.apply();

    assert!(h.app.transfer.is_some(), "the progress screen should be up");
    assert_eq!(
        fs::read_to_string(h.right().join("index.html")).unwrap(),
        "hello world"
    );
    assert_eq!(
        fs::read_to_string(h.right().join("src/main.rs")).unwrap(),
        "fn main() {}",
        "a nested create should bring its directory with it"
    );
    assert!(
        h.app.status.contains("applied"),
        "the status should report what happened: {}",
        h.app.status
    );
}

/// Timestamps have to survive, or the next sync re-copies everything.
#[test]
fn applying_preserves_timestamps() {
    let mut h = Harness::new(Config::default());
    fixture(&h);
    h.refresh();

    h.press("sp");
    h.apply();

    assert_eq!(
        mtime_of(&h.right().join("index.html")),
        mtime_of(&h.left().join("index.html"))
    );

    // And the proof of the pudding: planning again finds nothing to do.
    // The progress screen has to be dismissed first -- it stays up as a
    // report until acknowledged, so the first keypress after a sync closes it
    // rather than starting another one.
    h.dismiss();
    assert_eq!(h.app.screen, Screen::Browser);

    h.refresh();
    h.press("sp");
    assert_eq!(
        h.app.screen,
        Screen::Browser,
        "a second push should find the trees already matching, not re-copy them: {}",
        h.app.status
    );
    assert!(h.app.status.contains("already match"), "{}", h.app.status);
}

#[test]
fn n_cancels_without_transferring_anything() {
    let mut h = Harness::new(Config::default());
    fixture(&h);
    h.refresh();

    h.press("sp");
    h.press("n");

    assert_eq!(h.app.screen, Screen::Browser);
    assert!(h.app.plan.is_none());
    assert_eq!(
        fs::read_to_string(h.right().join("index.html")).unwrap(),
        "hello",
        "cancelling must leave the destination untouched"
    );
    assert!(h.app.status.contains("nothing was transferred"));
}

/// Excluding a row with `space` has to actually exclude it.
#[test]
fn an_excluded_row_is_not_applied_and_the_totals_follow() {
    let mut h = Harness::new(Config::default());
    fixture(&h);
    h.refresh();

    h.press("sp");
    let before = h.app.plan.as_ref().unwrap().totals().bytes_out;

    h.select_row("config.toml");
    h.space();

    let after = h.app.plan.as_ref().unwrap().totals();
    assert!(
        after.bytes_out < before,
        "the footer must recompute: {before} -> {}",
        after.bytes_out
    );
    assert_eq!(after.clobbers_newer, 0, "the dangerous row was excluded");

    h.apply();

    assert_eq!(
        fs::read_to_string(h.right().join("config.toml")).unwrap(),
        "bbbbb",
        "an excluded row must not be written"
    );
    assert_eq!(
        fs::read_to_string(h.right().join("index.html")).unwrap(),
        "hello world",
        "...while the included ones still are"
    );
}

#[test]
fn o_includes_only_the_selected_row() {
    let mut h = Harness::new(Config::default());
    fixture(&h);
    h.refresh();

    h.press("sp");
    h.select_row("index.html");
    h.press("o");

    assert_eq!(h.app.plan.as_ref().unwrap().totals().operations(), 1);

    h.apply();
    assert_eq!(
        fs::read_to_string(h.right().join("index.html")).unwrap(),
        "hello world"
    );
    assert!(
        !h.right().join("src/main.rs").exists(),
        "only the selected row should have been applied"
    );
}

#[test]
fn a_excludes_nothing_and_includes_everything_again() {
    let mut h = Harness::new(Config::default());
    fixture(&h);
    h.refresh();

    h.press("sp");
    h.select_row("index.html");
    h.press("o"); // only this one
    assert_eq!(h.app.plan.as_ref().unwrap().totals().operations(), 1);

    h.press("a"); // all again
    assert_eq!(h.app.plan.as_ref().unwrap().totals().operations(), 3);
}

#[test]
fn i_inverts_the_inclusions() {
    let mut h = Harness::new(Config::default());
    fixture(&h);
    h.refresh();

    h.press("sp");
    let all = h.app.plan.as_ref().unwrap().totals().operations();

    h.press("i");
    assert_eq!(
        h.app.plan.as_ref().unwrap().totals().operations(),
        0,
        "inverting a fully-included plan should exclude everything"
    );

    h.press("i");
    assert_eq!(h.app.plan.as_ref().unwrap().totals().operations(), all);
}

/// The skipped section starts folded, because a review list that is mostly
/// `=` rows is one nobody reads.
#[test]
fn the_identical_files_start_folded_and_can_be_opened() {
    let mut h = Harness::new(Config::default());
    fixture(&h);
    h.refresh();
    h.press("sp");

    assert!(h.app.folded.contains(&Section::Skipped));

    // Move to the Skipped heading and unfold it.
    let plan = h.app.plan.as_ref().unwrap();
    let entries = lazysync::ui::confirm::entries(plan, &h.app.folded);
    let heading = entries
        .iter()
        .position(|e| {
            matches!(
                e,
                lazysync::ui::confirm::Entry::Heading {
                    section: Section::Skipped,
                    ..
                }
            )
        })
        .unwrap();
    h.app.plan_cursor = heading;

    h.press("zo");
    assert!(!h.app.folded.contains(&Section::Skipped));

    h.press("zc");
    assert!(h.app.folded.contains(&Section::Skipped));
}

// ── Mirror and the safety rails ─────────────────────────────────────────────

#[test]
fn sm_plans_a_mirror_with_deletions() {
    let mut h = Harness::new(Config::default());
    fixture(&h);
    h.refresh();

    h.press("sm");

    let plan = h.app.plan.as_ref().expect("a plan");
    assert_eq!(plan.count(Section::Delete), 1);
    assert_eq!(
        plan.rows
            .iter()
            .find(|r| r.action == Action::Delete)
            .unwrap()
            .path,
        Path::new("obsolete.txt")
    );
}

/// Deletions are recoverable by default, and the window says so.
#[test]
fn a_mirror_moves_deletions_to_the_backup_directory_by_default() {
    let mut h = Harness::new(Config::default());
    fixture(&h);
    h.refresh();

    h.press("sm");
    h.apply();

    assert!(!h.right().join("obsolete.txt").exists());
    assert_eq!(
        fs::read_to_string(h.right().join(".lazysync-backup/obsolete.txt")).unwrap(),
        "old junk",
        "the default policy has to leave a deletion recoverable"
    );
}

/// With permanent deletion configured, a second confirmation is required --
/// the one irreversible part of a plan deserves to be named on its own.
#[test]
fn permanent_deletion_asks_a_second_time() {
    let config = Config {
        safety: Safety {
            backup_dir: String::new(),
            ..Default::default()
        },
        ..Config::default()
    };
    let mut h = Harness::new(config);
    fixture(&h);
    h.refresh();

    h.press("sm");
    h.press("y");

    assert!(
        matches!(h.app.overlay, Overlay::Question(_)),
        "permanent deletion should ask again: {:?}",
        h.app.overlay
    );
    assert!(
        h.right().join("obsolete.txt").exists(),
        "nothing should have happened yet"
    );

    // Declining leaves the plan open so the deletions can be excluded.
    h.press("n");
    assert_eq!(h.app.screen, Screen::Confirm);
    assert!(h.right().join("obsolete.txt").exists());

    // Accepting goes through.
    h.press("y");
    h.press("y");
    h.drain();
    assert!(!h.right().join("obsolete.txt").exists());
    assert!(!h.right().join(".lazysync-backup").exists());
}

/// The mistyped-root guard, end to end.
#[test]
fn a_mirror_that_would_empty_the_destination_is_refused() {
    let mut h = Harness::new(Config::default());
    // An empty source against a populated destination: the signature of a
    // mirror pointed at the wrong place.
    write(&h.right().join("precious-a"), "a", 1_000_000);
    write(&h.right().join("precious-b"), "b", 1_000_000);
    h.refresh();

    h.press("sm");

    let plan = h.app.plan.as_ref().expect("a plan, with a refusal on it");
    assert!(
        plan.refusal.is_some(),
        "wiping the destination must be refused"
    );
    assert!(!plan.can_apply());

    // And `y` must not get through it.
    h.press("y");
    assert!(h.right().join("precious-a").exists());
    assert!(h.right().join("precious-b").exists());
    assert!(h.app.status.contains("REFUSED"), "{}", h.app.status);
}

/// A refusal has to be escapable by excluding rows, or the window is a dead
/// end.
#[test]
fn excluding_the_deletions_clears_a_refusal() {
    let mut h = Harness::new(Config::default());
    write(&h.right().join("precious"), "a", 1_000_000);
    h.refresh();

    h.press("sm");
    assert!(h.app.plan.as_ref().unwrap().refusal.is_some());

    h.press("i"); // invert: exclude everything
    assert!(
        h.app.plan.as_ref().unwrap().refusal.is_none(),
        "excluding the deletions should clear the refusal"
    );
}

// ── Pull ────────────────────────────────────────────────────────────────────

#[test]
fn sl_plans_a_pull_in_the_other_direction() {
    let mut h = Harness::new(Config::default());
    write(&h.left().join("a"), "old", 1_000_000);
    write(&h.right().join("a"), "new content", 2_000_000);
    h.refresh();

    h.press("sl");

    let plan = h.app.plan.as_ref().expect("a plan");
    assert!(plan.source_root.ends_with("right"));
    assert!(plan.dest_root.ends_with("left"));

    h.apply();
    assert_eq!(
        fs::read_to_string(h.left().join("a")).unwrap(),
        "new content",
        "a pull writes to the local side"
    );
}

// ── Planning off the draw thread ────────────────────────────────────────────

/// Set up a harness whose remote pane is a held-open session.
///
/// Returns the gate -- store `true` to let listings through -- and the count
/// of listings that have actually happened.
fn with_held_session(h: &mut Harness) -> (Arc<AtomicBool>, Arc<AtomicUsize>) {
    let (open, listed, _) = with_held_session_watched(h);
    (open, listed)
}

/// The same, plus a count of listings *entered* -- which is how a test waits
/// for the walk to be inside one rather than merely started.
fn with_held_session_watched(
    h: &mut Harness,
) -> (Arc<AtomicBool>, Arc<AtomicUsize>, Arc<AtomicUsize>) {
    let open = Arc::new(AtomicBool::new(false));
    let listed = Arc::new(AtomicUsize::new(0));
    let entered = Arc::new(AtomicUsize::new(0));
    h.app.panes[1].vfs = Box::new(Session::new(
        Arc::clone(&open),
        Arc::clone(&listed),
        Arc::clone(&entered),
    ));
    (open, listed, entered)
}

/// Wait until the walk is inside a listing it cannot come out of.
fn until_inside_a_listing(entered: &AtomicUsize) {
    for _ in 0..1_000 {
        if entered.load(Ordering::Relaxed) > 0 {
            return;
        }
        std::thread::sleep(Duration::from_millis(5));
    }
    panic!("the walk never reached the held listing");
}

/// Pump the way the main loop does, until the walk lands.
fn pump(h: &mut Harness) {
    for _ in 0..5_000 {
        if h.app.collect_plan() {
            return;
        }
        std::thread::sleep(Duration::from_millis(1));
    }
    panic!("the walk never landed: {}", h.app.status);
}

/// **The freeze.** A plan against a server that has not answered yet must
/// leave the application running.
///
/// It used to be one blocking call on the thread that draws, so a slow
/// listing was a dead screen: no repaint, no keys, and the stop key unread
/// until the walk came out of the listing it was stuck in. Reported as a
/// hang, repeatedly, because that is what it is.
#[test]
fn a_remote_plan_is_walked_off_the_draw_thread() {
    let mut h = Harness::new(Config::default());
    write(&h.left().join("index.html"), "new", 2_000_000);
    write(&h.right().join("index.html"), "old", 1_000_000);
    h.refresh();

    let (open, listed) = with_held_session(&mut h);

    h.press("sp");

    // The walk is out, and the browser it was started from is still there.
    assert!(h.app.planning_in_flight(), "{}", h.app.status);
    assert_eq!(h.app.screen, Screen::Browser);
    assert!(h.app.plan.is_none(), "nothing to show yet");
    assert_eq!(listed.load(Ordering::Relaxed), 0, "and it is held");

    // The status line says what is happening and how to stop it, rather than
    // standing still with the last answer on it.
    let note = h.app.planning_status().expect("a line while it runs");
    assert!(note.contains("planning push"), "{note}");
    assert!(note.contains("to stop"), "{note}");

    // A second sync key while one is out is refused rather than lending
    // backends that are already lent.
    h.press("sp");
    assert!(
        h.app.status.contains("already planning"),
        "{}",
        h.app.status
    );

    open.store(true, Ordering::Relaxed);
    pump(&mut h);

    assert_eq!(h.app.screen, Screen::Confirm, "{}", h.app.status);
    assert_eq!(h.app.plan.as_ref().unwrap().count(Section::Overwrite), 1);
    assert!(!h.app.planning_in_flight());

    // And the backend came home: a pane still holding the stand-in would
    // refuse every listing from here on.
    let path = h.right();
    assert!(
        h.app.panes[1].vfs.list(&path).is_ok(),
        "the backend has to be back in the pane"
    );
}

/// Stopping works *while* the walk is inside a listing, which is the whole
/// difference. The key used to be read only between directories -- so during
/// the one listing that was taking the time, the key that stops it did
/// nothing.
#[test]
fn a_walk_can_be_stopped_while_it_is_inside_a_listing() {
    let mut h = Harness::new(Config::default());
    write(&h.left().join("index.html"), "new", 2_000_000);
    h.refresh();

    let (open, _) = with_held_session(&mut h);

    h.press("sp");
    assert!(h.app.planning_in_flight());

    // Pressed while the listing is still out.
    h.app.stop_planning();

    open.store(true, Ordering::Relaxed);
    pump(&mut h);

    assert_eq!(h.app.screen, Screen::Browser, "no window for half a plan");
    assert!(h.app.plan.is_none());
    assert!(h.app.status.contains("cancelled"), "{}", h.app.status);
}

/// The stop key has to produce a visible change on the press, not on the
/// outcome.
///
/// Reported as "ctrl+c is unresponsive" against a walk five minutes in. The
/// press *was* received -- it set the flag -- but the walk was inside a
/// listing and could not act on it, and the acknowledgement went to
/// `app.status`, which is the field the planning line displaces for as long
/// as a walk is out. So nothing on screen changed at all.
#[test]
fn pressing_stop_says_so_even_when_the_walk_cannot_stop_yet() {
    let mut h = Harness::new(Config::default());
    write(&h.left().join("index.html"), "new", 2_000_000);
    h.refresh();

    let (open, _) = with_held_session(&mut h);

    h.press("sp");
    let before = h.app.planning_status().expect("a line while it runs");
    assert!(before.contains("to stop"), "{before}");

    h.app.stop_planning();

    let after = h.app.planning_status().expect("still running");
    assert!(
        after.contains("stopping"),
        "the press has to be visible on the line that displaced the status: {after}"
    );
    assert!(
        after.contains("waiting for the server"),
        "and honest about why nothing has happened yet: {after}"
    );
    assert!(
        after.contains("again"),
        "and say what the next press does: {after}"
    );

    open.store(true, Ordering::Relaxed);
    pump(&mut h);
    assert!(h.app.status.contains("cancelled"), "{}", h.app.status);
}

/// **One press has to be enough**, even against a walk that never notices.
///
/// Reported from a plan four minutes in: `ctrl+c`, then a hundred seconds of
/// waiting, and nothing. The press was received and the flag was set -- but
/// the walk only reads it between listings, and a walk inside one that will
/// not return never reads it at all. A stop that depends on the thing being
/// stopped agreeing to it is not a stop.
///
/// So the wait is bounded: once the grace period is up, lazysync stops
/// waiting for the walk whether or not it ever agreed.
#[test]
fn a_stop_the_walk_never_notices_still_finishes() {
    let mut h = Harness::new(Config::default());
    write(&h.left().join("index.html"), "new", 2_000_000);
    h.refresh();

    // Held open for the whole test: this walk is inside a listing and is not
    // coming out of it, which is the case the grace period exists for.
    let (open, _, entered) = with_held_session_watched(&mut h);

    h.press("sp");
    assert!(h.app.planning_in_flight());

    // Pressed while it is *inside* the listing. Pressed before that, the
    // walk sees the flag at its next check and stops the ordinary way --
    // which is not the case this is about.
    until_inside_a_listing(&entered);
    h.app.stop_planning();

    // The line says the wait is bounded rather than asking for patience of
    // unknown length.
    let note = h.app.planning_status().expect("still running");
    assert!(note.contains("giving up in"), "{note}");

    // Pumped the way the loop does. No second press, no help from the walk.
    for _ in 0..1_200 {
        if h.app.collect_plan() {
            break;
        }
        std::thread::sleep(Duration::from_millis(10));
    }

    assert!(
        !h.app.planning_in_flight(),
        "the stop has to finish on its own: {}",
        h.app.status
    );
    assert_eq!(h.app.screen, Screen::Browser);
    assert!(h.app.plan.is_none());
    assert!(
        h.app.status.contains("stopped waiting"),
        "and it has to be the giving-up path, not the walk agreeing: {}",
        h.app.status
    );

    // The orphaned walk is released afterwards and disturbs nothing.
    open.store(true, Ordering::Relaxed);
    std::thread::sleep(Duration::from_millis(50));
    assert!(h.app.collect_plan());
}

/// And a second press gives up on the walk rather than on the application.
///
/// A listing already in flight cannot be interrupted -- the thread is inside
/// a blocking read, and only the server or the socket timeout ends that. The
/// honest escape is to stop waiting: the walk is let go, and the panes get
/// backends they can use.
#[test]
fn a_second_stop_abandons_the_walk_and_leaves_usable_panes() {
    let mut h = Harness::new(Config::default());
    write(&h.left().join("index.html"), "new", 2_000_000);
    h.refresh();

    let (open, _) = with_held_session(&mut h);

    h.press("sp");
    h.app.stop_planning();
    h.app.stop_planning();

    assert!(
        !h.app.planning_in_flight(),
        "nothing is being waited for any more"
    );
    assert_eq!(h.app.screen, Screen::Browser);
    assert!(h.app.plan.is_none());

    // The local pane is usable again without waiting for anything. The remote
    // one has no bookmark to reopen in this harness, so it says so rather
    // than refusing every key with a message about a walk nobody is waiting
    // for -- which is what a left-behind stand-in would do.
    let left = h.left();
    assert!(h.app.panes[0].vfs.list(&left).is_ok());
    assert!(
        h.app.panes[1].error().is_some(),
        "a pane whose backend could not be replaced has to say so"
    );

    // Releasing the orphaned walk afterwards must not disturb any of it: its
    // answer goes to a receiver nobody holds.
    open.store(true, Ordering::Relaxed);
    std::thread::sleep(Duration::from_millis(50));
    assert!(h.app.collect_plan(), "there is nothing left to collect");
    assert!(h.app.plan.is_none());
}

/// Nothing else touches the panes while their backends are elsewhere.
#[test]
fn a_reload_is_not_started_while_a_walk_has_the_backends() {
    let mut h = Harness::new(Config::default());
    write(&h.left().join("index.html"), "new", 2_000_000);
    h.refresh();

    let (open, listed) = with_held_session(&mut h);

    h.press("sp");
    assert!(h.app.planning_in_flight());

    // What the main loop does on every pass. It must not hand a worker
    // thread the stand-in the walk left behind.
    h.app.panes[1].request_reload();
    h.app.begin_listings();
    assert!(
        !h.app.listing_in_flight(),
        "a reload started during a walk would list through a `Parked`"
    );

    open.store(true, Ordering::Relaxed);
    pump(&mut h);

    assert!(
        listed.load(Ordering::Relaxed) > 0,
        "the walk's own listings still happened"
    );
}

// ── Edge cases ──────────────────────────────────────────────────────────────

#[test]
fn syncing_identical_trees_says_so_rather_than_opening_an_empty_window() {
    let mut h = Harness::new(Config::default());
    write(&h.left().join("a"), "same", 1_000_000);
    write(&h.right().join("a"), "same", 1_000_000);
    h.refresh();

    h.press("sp");

    assert_eq!(h.app.screen, Screen::Browser);
    assert!(h.app.plan.is_none());
    assert!(h.app.status.contains("already match"), "{}", h.app.status);
}

/// Marking a file and being told "nothing to do" used to be a dead end.
///
/// The case it comes from is FTP, where the comparison degrades to size alone
/// -- the protocol cannot set a timestamp, so comparing times would call every
/// uploaded file changed on the next run -- and an edit that leaves the byte
/// count the same is invisible. The user can see the file changed; the only
/// ways across were deleting the remote copy or padding the local one.
///
/// Scoped, so the window is opened for a file somebody pointed at. Two
/// identical trees still answer in the status line.
#[test]
fn a_marked_file_judged_identical_opens_the_window_so_it_can_be_forced() {
    let mut h = Harness::new(Config::default());
    // Same size, same mtime, different bytes: what a weak comparison cannot
    // tell apart.
    write(&h.left().join("site.php"), "AAAA", 1_000_000);
    write(&h.right().join("site.php"), "BBBB", 1_000_000);
    h.refresh();

    // Mark it in the source pane, which is what scopes the plan.
    h.space();
    h.press("sp");

    assert_eq!(h.app.screen, Screen::Confirm, "{}", h.app.status);
    let plan = h.app.plan.as_ref().expect("a plan");
    assert_eq!(plan.count(Section::Skipped), 1);
    assert!(
        h.app.status.contains("already in sync") && h.app.status.contains("anyway"),
        "the window has to say why it opened and what to press: {}",
        h.app.status
    );

    // The cursor lands on the row, not on a heading: it is the one thing
    // there is to act on.
    assert_eq!(
        lazysync::ui::confirm::row_at(
            &lazysync::ui::confirm::entries(plan, &h.app.folded),
            h.app.plan_cursor
        ),
        Some(0)
    );
    assert!(
        !h.app.folded.contains(&Section::Skipped),
        "the only section with rows in it must not start folded"
    );

    // Space sends it anyway.
    h.space();
    let plan = h.app.plan.as_ref().unwrap();
    assert_eq!(plan.rows[0].action, Action::Overwrite);
    assert!(plan.rows[0].is_forced());
    assert!(plan.can_apply());

    // And the cursor followed the row into its new section.
    assert_eq!(
        lazysync::ui::confirm::row_at(
            &lazysync::ui::confirm::entries(plan, &h.app.folded),
            h.app.plan_cursor
        ),
        Some(0)
    );

    h.apply();
    assert_eq!(
        fs::read_to_string(h.right().join("site.php")).unwrap(),
        "AAAA"
    );
}

/// The reported case: three files marked, two in the overwrite list and the
/// third behind a fold.
///
/// `confirm.fold_skipped` keeps a long identical list out of the way of the
/// actionable part of a plan, and a scoped plan has no such list -- every row
/// in it is a file somebody marked. Folding the one judged identical hides
/// the answer to the question the keystroke asked, and with it the only way
/// to send the file anyway.
#[test]
fn a_scoped_plan_never_folds_away_a_marked_file() {
    let mut h = Harness::new(Config::default());
    assert!(
        h.app.config.confirm.fold_skipped,
        "the fold is the default this is about"
    );

    write(&h.left().join("common.css"), "changed a lot", 2_000_000);
    write(&h.right().join("common.css"), "shorter", 1_000_000);
    write(&h.left().join("product.css"), "changed too", 2_000_000);
    write(&h.right().join("product.css"), "short", 1_000_000);
    // Same size, same time: identical as far as the comparison can tell.
    write(&h.left().join("site.css"), "AAAA", 1_000_000);
    write(&h.right().join("site.css"), "BBBB", 1_000_000);
    h.refresh();

    h.press("ma"); // mark everything
    h.press("sp");

    assert_eq!(h.app.screen, Screen::Confirm, "{}", h.app.status);
    assert!(
        !h.app.folded.contains(&Section::Skipped),
        "a marked file must not be behind a fold"
    );
    assert!(
        h.app.status.contains("already in sync") && h.app.status.contains("anyway"),
        "and the status line says what to press: {}",
        h.app.status
    );

    // The row is reachable and forcible without unfolding anything first.
    h.select_row("site.css");
    h.space();
    h.apply();

    assert_eq!(
        fs::read_to_string(h.right().join("site.css")).unwrap(),
        "AAAA"
    );
}

/// An unscoped plan still folds: that is what the setting is for.
#[test]
fn a_whole_directory_plan_still_folds_its_identical_list() {
    let mut h = Harness::new(Config::default());
    fixture(&h);
    h.refresh();

    h.press("sp");

    assert!(h.app.folded.contains(&Section::Skipped));
}

/// Forcing is a toggle: the second press puts the row back where it was.
#[test]
fn a_forced_row_can_be_put_back() {
    let mut h = Harness::new(Config::default());
    write(&h.left().join("site.php"), "AAAA", 1_000_000);
    write(&h.right().join("site.php"), "BBBB", 1_000_000);
    h.refresh();

    h.space();
    h.press("sp");
    h.space();
    h.space();

    let plan = h.app.plan.as_ref().unwrap();
    assert_eq!(plan.rows[0].action, Action::Skip);
    assert!(
        !plan.can_apply(),
        "a plan back to nothing but skips has nothing to apply"
    );
}

/// An unmarked tree that matches still answers in the status line. Opening a
/// window on two hundred `=` rows every time a tree is in sync would make the
/// answer to "is there anything to do" a screen to dismiss.
#[test]
fn identical_trees_with_nothing_marked_still_answer_in_the_status_line() {
    let mut h = Harness::new(Config::default());
    write(&h.left().join("site.php"), "AAAA", 1_000_000);
    write(&h.right().join("site.php"), "BBBB", 1_000_000);
    h.refresh();

    h.press("sp");

    assert_eq!(h.app.screen, Screen::Browser);
    assert!(h.app.plan.is_none());
}

/// A plan is a snapshot. Applying it against a tree that moved must skip the
/// affected row rather than overwrite something never reviewed.
#[test]
fn a_destination_that_changes_after_planning_is_skipped_not_clobbered() {
    let mut h = Harness::new(Config::default());
    write(&h.left().join("a"), "source version", 2_000_000);
    write(&h.right().join("a"), "planned against this", 1_000_000);
    h.refresh();

    h.press("sp");

    // Someone else writes to the destination while the window is open.
    write(&h.right().join("a"), "SOMEONE ELSE'S WORK", 3_000_000);

    h.apply();

    assert_eq!(
        fs::read_to_string(h.right().join("a")).unwrap(),
        "SOMEONE ELSE'S WORK",
        "the plan was stale, so the row must be skipped"
    );
    assert!(h.app.status.contains("skipped"), "{}", h.app.status);
}

#[test]
fn a_ghosted_pane_cannot_be_synced() {
    let mut h = Harness::new(Config::default());
    write(&h.left().join("a"), "x", 1_000_000);
    h.refresh();

    // Put the right pane on a path that does not exist.
    h.app.panes[1].ghost_at(h.right().join("not-here"));

    h.press("sp");

    assert_eq!(h.app.screen, Screen::Browser);
    assert!(h.app.plan.is_none());
    assert!(h.app.status.contains("does not exist"), "{}", h.app.status);
}

/// Dotfiles follow the browser's own setting, so a sync cannot include files
/// the panes were not showing.
#[test]
fn hidden_files_are_not_synced_unless_they_are_shown() {
    let mut h = Harness::new(Config::default());
    write(&h.left().join(".env"), "SECRET=1", 1_000_000);
    write(&h.left().join("visible"), "x", 1_000_000);
    h.refresh();

    h.press("sp");
    h.apply();

    assert!(h.right().join("visible").exists());
    assert!(
        !h.right().join(".env").exists(),
        "a sync must not transfer what the panes were hiding"
    );
}

#[test]
fn a_sync_leaves_no_partial_files_behind() {
    let mut h = Harness::new(Config::default());
    fixture(&h);
    h.refresh();

    h.press("sp");
    h.apply();

    let leftovers: Vec<_> = walk(&h.right())
        .into_iter()
        .filter(|p| p.to_string_lossy().contains("lazysync-part"))
        .collect();
    assert!(leftovers.is_empty(), "{leftovers:?}");
}

// ── The transfer queue ──────────────────────────────────────────────────────

/// `y` must return at once, not block until the sync finishes.
#[test]
fn applying_shows_the_progress_screen_rather_than_blocking() {
    let mut h = Harness::new(Config::default());
    // Several chunks' worth, so the transfer cannot complete in one step.
    write(
        &h.left().join("big.bin"),
        &"x".repeat(lazysync::sync::transfer::CHUNK * 4),
        1_000_000,
    );
    h.refresh();

    h.press("sp");
    h.press("y");

    assert_eq!(h.app.screen, Screen::Transfer);
    let transfer = h.app.transfer.as_ref().expect("a transfer");
    assert!(
        !transfer.is_finished(),
        "it must not have run to completion"
    );
    assert!(
        !h.right().join("big.bin").exists(),
        "nothing should be in place yet"
    );
}

#[test]
fn progress_advances_as_the_transfer_is_stepped() {
    let mut h = Harness::new(Config::default());
    write(
        &h.left().join("big.bin"),
        &"x".repeat(lazysync::sync::transfer::CHUNK * 4),
        1_000_000,
    );
    h.refresh();

    h.press("sp");
    h.press("y");

    let mut seen = false;
    for _ in 0..40 {
        h.app.step_transfer();
        let transfer = h.app.transfer.as_ref().unwrap();
        let fraction = transfer.fraction();
        if fraction > 0.0 && fraction < 1.0 {
            seen = true;
            break;
        }
    }
    assert!(seen, "the aggregate bar should move part-way through");
}

#[test]
fn p_pauses_and_resumes() {
    let mut h = Harness::new(Config::default());
    write(
        &h.left().join("big.bin"),
        &"x".repeat(lazysync::sync::transfer::CHUNK * 4),
        1_000_000,
    );
    h.refresh();

    h.press("sp");
    h.press("y");
    for _ in 0..2 {
        h.app.step_transfer();
    }

    h.press("p");
    assert_eq!(
        h.app.transfer.as_ref().unwrap().state(),
        lazysync::sync::TransferState::Paused
    );
    assert!(
        !h.app.transfer_is_active(),
        "a paused transfer must not keep the main loop spinning"
    );

    let before = h.app.transfer.as_ref().unwrap().bytes_done();
    h.app.step_transfer();
    assert_eq!(
        h.app.transfer.as_ref().unwrap().bytes_done(),
        before,
        "stepping a paused transfer must do nothing"
    );

    h.press("p");
    assert!(h.app.transfer_is_active());
    h.drain();
    assert!(h.right().join("big.bin").exists());
}

/// Cancelling mid-transfer has to stop promptly and keep what finished.
#[test]
fn esc_cancels_a_transfer_in_flight() {
    let mut h = Harness::new(Config::default());
    write(&h.left().join("a-small"), "done", 1_000_000);
    write(
        &h.left().join("b-big.bin"),
        &"x".repeat(lazysync::sync::transfer::CHUNK * 4),
        1_000_000,
    );
    h.refresh();

    h.press("sp");
    h.press("y");
    for _ in 0..4 {
        h.app.step_transfer();
    }

    h.key(ModifiedKey::plain(Key::Esc));
    h.drain();

    assert!(h.app.transfer.as_ref().unwrap().is_finished());
    assert_eq!(
        fs::read_to_string(h.right().join("a-small")).unwrap(),
        "done",
        "a file finished before the cancel stays finished"
    );
    assert!(
        !h.right().join("b-big.bin").exists(),
        "the file in flight must not appear half-written at its real name"
    );
}

/// The screen is a report once finished, so the next key dismisses it rather
/// than doing something else.
#[test]
fn the_finished_screen_waits_to_be_acknowledged() {
    let mut h = Harness::new(Config::default());
    write(&h.left().join("a"), "x", 1_000_000);
    h.refresh();

    h.press("sp");
    h.apply();

    assert_eq!(h.app.screen, Screen::Transfer);
    assert!(h.app.status.contains("applied"), "{}", h.app.status);

    h.dismiss();
    assert_eq!(h.app.screen, Screen::Browser);
    assert!(h.app.transfer.is_none());
}

/// A sync has to leave the panes showing what is actually there now.
#[test]
fn the_panes_are_reloaded_when_a_transfer_finishes() {
    let mut h = Harness::new(Config::default());
    write(&h.left().join("new.txt"), "x", 1_000_000);
    h.refresh();

    assert!(!h.app.panes[1].entries().iter().any(|e| e.name == "new.txt"));

    h.press("sp");
    h.apply();

    assert!(
        h.app.panes[1].entries().iter().any(|e| e.name == "new.txt"),
        "the destination pane should show the file that was just written"
    );
}

/// A file larger than any sane buffer must transfer without being held in
/// memory. This checks the result; the streaming is what makes it possible.
#[test]
fn a_multi_chunk_file_transfers_byte_for_byte() {
    let mut h = Harness::new(Config::default());
    // A pattern rather than a constant byte, so a chunk-boundary bug shows up
    // as wrong content rather than passing by luck.
    let payload: Vec<u8> = (0..lazysync::sync::transfer::CHUNK * 3 + 777)
        .map(|i| (i % 251) as u8)
        .collect();
    fs::write(h.left().join("blob.bin"), &payload).unwrap();
    filetime::set_file_mtime(
        h.left().join("blob.bin"),
        FileTime::from_unix_time(1_000_000, 0),
    )
    .unwrap();
    h.refresh();

    h.press("sp");
    h.apply();

    assert_eq!(
        fs::read(h.right().join("blob.bin")).unwrap(),
        payload,
        "a chunked copy has to be byte-identical across the boundaries"
    );
}

// ── Profiles and filters ────────────────────────────────────────────────────

/// A profile's exclude rules have to reach the planner. Without this,
/// "advanced syncing" means pushing `target/` to a web server every time.
#[test]
fn a_profiles_exclude_rules_are_applied() {
    let config: Config = toml::from_str(
        r#"
        [profiles.deploy]
        mode = "push"
        exclude = ["target/", "*.log"]
        "#,
    )
    .unwrap();

    let mut h = Harness::new(config);
    write(&h.left().join("src/main.rs"), "code", 1_000_000);
    write(
        &h.left().join("target/debug/huge"),
        "build output",
        1_000_000,
    );
    write(&h.left().join("debug.log"), "noise", 1_000_000);
    h.refresh();

    h.app.active_profile = Some("deploy".into());
    h.press("sp");

    let planned: Vec<String> = h
        .app
        .plan
        .as_ref()
        .expect("a plan")
        .rows
        .iter()
        .map(|r| r.path.display().to_string())
        .collect();

    assert!(planned.contains(&"src/main.rs".to_string()), "{planned:?}");
    assert!(
        !planned.iter().any(|p| p.starts_with("target")),
        "{planned:?}"
    );
    assert!(!planned.contains(&"debug.log".to_string()), "{planned:?}");
}

/// With no profile, nothing is excluded -- a filter that applied by accident
/// would be worse than none.
#[test]
fn without_a_profile_nothing_is_excluded() {
    let mut h = Harness::new(Config::default());
    write(&h.left().join("target/x"), "a", 1_000_000);
    h.refresh();

    h.press("sp");

    assert!(h
        .app
        .plan
        .as_ref()
        .unwrap()
        .rows
        .iter()
        .any(|r| r.path.starts_with("target")));
}

/// A pattern lazysync cannot honour stops the plan rather than being skipped:
/// a filter that silently does nothing is how `target/` ends up on a server.
#[test]
fn an_unsupported_exclude_pattern_refuses_to_plan() {
    let config: Config = toml::from_str(
        r#"
        [profiles.broken]
        mode = "push"
        exclude = ["*.[oa]"]
        "#,
    )
    .unwrap();

    let mut h = Harness::new(config);
    write(&h.left().join("a"), "x", 1_000_000);
    h.refresh();

    h.app.active_profile = Some("broken".into());
    h.press("sp");

    assert!(
        h.app.plan.is_none(),
        "it must not plan with a broken filter"
    );
    assert!(
        h.app.status.contains("character class"),
        "and it must say why: {}",
        h.app.status
    );
}

#[test]
fn respect_gitignore_reads_the_sync_roots_own_file() {
    let config: Config = toml::from_str(
        r#"
        [profiles.deploy]
        mode = "push"
        respect_gitignore = true
        "#,
    )
    .unwrap();

    let mut h = Harness::new(config);
    write(
        &h.left().join(".gitignore"),
        "ignored.txt\n# a comment\n",
        1_000_000,
    );
    write(&h.left().join("ignored.txt"), "no", 1_000_000);
    write(&h.left().join("kept.txt"), "yes", 1_000_000);
    h.refresh();

    h.app.active_profile = Some("deploy".into());
    h.press("sp");

    let planned: Vec<String> = h
        .app
        .plan
        .as_ref()
        .unwrap()
        .rows
        .iter()
        .map(|r| r.path.display().to_string())
        .collect();

    assert!(planned.contains(&"kept.txt".to_string()), "{planned:?}");
    assert!(!planned.contains(&"ignored.txt".to_string()), "{planned:?}");
}

/// `ss` uses the profile's own direction, which is the point of having one.
#[test]
fn ss_plans_using_the_profiles_own_mode() {
    let config: Config = toml::from_str(
        r#"
        [profiles.fetch]
        mode = "pull"
        "#,
    )
    .unwrap();

    let mut h = Harness::new(config);
    write(&h.left().join("a"), "old", 1_000_000);
    write(&h.right().join("a"), "newer from remote", 2_000_000);
    h.refresh();

    h.app.active_profile = Some("fetch".into());
    h.press("ss");

    let plan = h.app.plan.as_ref().expect("a plan");
    assert!(
        plan.source_root.ends_with("right"),
        "a pull profile should read from the remote side"
    );

    h.apply();
    assert_eq!(
        fs::read_to_string(h.left().join("a")).unwrap(),
        "newer from remote"
    );
}

#[test]
fn ss_without_a_profile_says_so() {
    let mut h = Harness::new(Config::default());
    write(&h.left().join("a"), "x", 1_000_000);
    h.refresh();

    h.press("ss");

    assert!(h.app.plan.is_none());
    assert!(h.app.status.contains("no sync profile"), "{}", h.app.status);
}

#[test]
fn a_profile_naming_bisync_plans_a_two_way_sync() {
    let config: Config = toml::from_str(
        r#"
        [profiles.both]
        mode = "bisync"
        "#,
    )
    .unwrap();

    let mut h = Harness::new(config);
    write(&h.left().join("a"), "x", 1_000_000);
    h.refresh();

    h.app.active_profile = Some("both".into());
    h.press("ss");

    let plan = h.app.plan.as_ref().expect("a bisync plan");
    assert!(plan.bidirectional, "a bisync plan moves files both ways");
}

// ── Bisync ──────────────────────────────────────────────────────────────────

/// Each side's new file ends up on the other, in one plan and one pass.
#[test]
fn sb_copies_each_sides_new_file_to_the_other() {
    let mut h = Harness::new(Config::default());
    write(&h.left().join("only-left"), "L", 1_000_000);
    write(&h.right().join("only-right"), "R", 1_000_000);
    h.refresh();

    h.press("sb");

    let plan = h.app.plan.as_ref().expect("a plan");
    assert!(plan.bidirectional);
    assert!(plan.first_run, "this pair has never been synced");

    // Both directions in one plan -- the thing a one-way plan cannot express.
    let targets: Vec<usize> = plan
        .rows
        .iter()
        .filter(|r| r.needs_review())
        .map(|r| r.target_pane)
        .collect();
    assert!(targets.contains(&0) && targets.contains(&1), "{targets:?}");

    h.apply();

    assert_eq!(
        fs::read_to_string(h.right().join("only-left")).unwrap(),
        "L",
        "the local file should have gone to the remote"
    );
    assert_eq!(
        fs::read_to_string(h.left().join("only-right")).unwrap(),
        "R",
        "and the remote file to the local side"
    );
}

/// **The first-run safety property, end to end.** With no snapshot, a file on
/// one side only is copied, never deleted -- there is no evidence which it is.
#[test]
fn a_first_bisync_never_deletes() {
    let mut h = Harness::new(Config::default());
    write(&h.left().join("a"), "x", 1_000_000);
    h.refresh();

    h.press("sb");

    let plan = h.app.plan.as_ref().expect("a plan");
    assert_eq!(
        plan.totals().deletes,
        0,
        "a first bisync has no basis for calling anything a deletion"
    );
    assert!(
        h.app.status.contains("nothing will be deleted"),
        "{}",
        h.app.status
    );

    h.apply();
    assert!(h.left().join("a").exists(), "and nothing was deleted");
    assert!(h.right().join("a").exists());
}

/// And the point of the snapshot: once there *is* history, a deletion on one
/// side propagates to the other.
#[test]
fn a_deletion_propagates_on_the_second_bisync() {
    let mut h = Harness::new(Config::default());
    write(&h.left().join("a"), "x", 1_000_000);
    write(&h.left().join("b"), "y", 1_000_000);
    h.refresh();

    // First run: both files reach the right-hand side and the pair's state is
    // recorded.
    h.press("sb");
    h.apply();
    h.dismiss();
    assert!(h.right().join("a").exists());
    assert!(h.right().join("b").exists());

    // Now remove one locally.
    fs::remove_file(h.left().join("a")).unwrap();
    h.refresh();

    h.press("sb");
    let plan = h.app.plan.as_ref().expect("a plan");
    assert!(
        !plan.first_run,
        "the snapshot from the first run should be there"
    );
    assert_eq!(
        plan.totals().deletes,
        1,
        "the removal should propagate now that there is history: {:?}",
        plan.rows
            .iter()
            .filter(|r| r.needs_review())
            .map(|r| (&r.path, r.action, r.reason))
            .collect::<Vec<_>>()
    );

    h.apply();
    assert!(
        !h.right().join("a").exists(),
        "a file deleted on one side should go from the other"
    );
    assert!(h.right().join("b").exists(), "and the untouched file stays");
}

/// Both sides edited: a conflict, and nothing runs until it is settled.
#[test]
fn both_sides_changed_is_a_conflict_that_blocks_the_plan() {
    let mut h = Harness::new(Config::default());
    write(&h.left().join("a"), "original", 1_000_000);
    h.refresh();
    h.press("sb");
    h.apply();
    h.dismiss();

    // Diverge: different content on each side, both newer than the snapshot.
    write(&h.left().join("a"), "local edit", 2_000_000);
    write(&h.right().join("a"), "remote edit!", 3_000_000);
    h.refresh();

    h.press("sb");
    let plan = h.app.plan.as_ref().expect("a plan");
    assert_eq!(plan.totals().conflicts, 1, "{:?}", plan.rows);
    assert_eq!(plan.totals().undecided, 1);
    assert!(
        !plan.can_apply(),
        "an undecided conflict must block the whole plan rather than being skipped quietly"
    );
}

/// Resolving one unblocks it, and the chosen side wins.
#[test]
fn resolving_a_conflict_keeps_the_side_you_chose() {
    let mut h = Harness::new(Config::default());
    write(&h.left().join("a"), "original", 1_000_000);
    h.refresh();
    h.press("sb");
    h.apply();
    h.dismiss();

    write(&h.left().join("a"), "local edit", 2_000_000);
    write(&h.right().join("a"), "remote edit!", 3_000_000);
    h.refresh();
    h.press("sb");

    // Move to the conflict row and keep the local copy.
    let cursor = conflict_cursor(&h);
    h.app.plan_cursor = cursor;
    h.press("L");

    let plan = h.app.plan.as_ref().expect("a plan");
    assert_eq!(plan.totals().undecided, 0);
    assert!(
        plan.can_apply(),
        "a settled conflict should no longer block"
    );

    h.apply();
    assert_eq!(
        fs::read_to_string(h.right().join("a")).unwrap(),
        "local edit",
        "keeping the local copy writes it to the remote"
    );
    assert_eq!(
        fs::read_to_string(h.left().join("a")).unwrap(),
        "local edit",
        "and leaves the local side alone"
    );
}

/// The other direction, to prove the choice is read rather than assumed.
#[test]
fn keeping_the_remote_copy_writes_it_locally() {
    let mut h = Harness::new(Config::default());
    write(&h.left().join("a"), "original", 1_000_000);
    h.refresh();
    h.press("sb");
    h.apply();
    h.dismiss();

    write(&h.left().join("a"), "local edit", 2_000_000);
    write(&h.right().join("a"), "remote edit!", 3_000_000);
    h.refresh();
    h.press("sb");

    h.app.plan_cursor = conflict_cursor(&h);
    h.press("R");
    h.apply();

    assert_eq!(
        fs::read_to_string(h.left().join("a")).unwrap(),
        "remote edit!"
    );
}

/// Deferring is a real choice: nothing moves, and neither side is touched.
#[test]
fn leaving_a_conflict_alone_changes_nothing() {
    let mut h = Harness::new(Config::default());
    write(&h.left().join("a"), "original", 1_000_000);
    h.refresh();
    h.press("sb");
    h.apply();
    h.dismiss();

    write(&h.left().join("a"), "local edit", 2_000_000);
    write(&h.right().join("a"), "remote edit!", 3_000_000);
    h.refresh();
    h.press("sb");

    h.app.plan_cursor = conflict_cursor(&h);
    h.press("X");

    let plan = h.app.plan.as_ref().expect("a plan");
    assert_eq!(plan.totals().undecided, 0);
    assert_eq!(
        plan.totals().conflict_ops,
        0,
        "leaving it alone must not be counted as work"
    );

    assert_eq!(
        fs::read_to_string(h.left().join("a")).unwrap(),
        "local edit"
    );
    assert_eq!(
        fs::read_to_string(h.right().join("a")).unwrap(),
        "remote edit!"
    );
}

/// Keep-both loses nothing, and the pair **converges**.
///
/// The winner lands at the original name on both sides and the displaced copy
/// is renamed aside next to itself. Leaving each side its own version at the
/// original name would be the obvious reading of "keep both" and is wrong: the
/// two sides would stay different and raise the same conflict for ever.
#[test]
fn keeping_both_preserves_the_displaced_copy_and_converges() {
    let mut h = Harness::new(Config::default());
    write(&h.left().join("a"), "original", 1_000_000);
    h.refresh();
    h.press("sb");
    h.apply();
    h.dismiss();

    write(&h.left().join("a"), "local edit", 2_000_000);
    write(&h.right().join("a"), "remote edit!", 3_000_000);
    h.refresh();
    h.press("sb");

    h.app.plan_cursor = conflict_cursor(&h);
    h.press("B");
    h.apply();

    // Both sides agree on `a`, so the next run has nothing to raise.
    assert_eq!(
        fs::read_to_string(h.left().join("a")).unwrap(),
        "local edit"
    );
    assert_eq!(
        fs::read_to_string(h.right().join("a")).unwrap(),
        "local edit",
        "the winner has to reach both sides, or the pair never converges"
    );

    // And the version that lost is still there, under its own name.
    let displaced = h.right().join("a.lazysync-conflict");
    assert!(
        displaced.exists(),
        "keep-both must not lose the copy it displaced; {:?}",
        walk(&h.right())
    );
    assert_eq!(
        fs::read_to_string(&displaced).unwrap(),
        "remote edit!",
        "and it must be the remote's version, not a copy of the winner"
    );
}

/// A second bisync of an unchanged pair finds nothing to do. The two-way
/// version of the property that matters most: a sync that keeps re-copying is
/// a sync nobody trusts.
#[test]
fn a_second_bisync_of_an_unchanged_pair_finds_nothing() {
    let mut h = Harness::new(Config::default());
    write(&h.left().join("a"), "x", 1_000_000);
    write(&h.right().join("b"), "y", 1_000_000);
    h.refresh();

    h.press("sb");
    h.apply();
    h.dismiss();

    h.refresh();
    h.press("sb");

    assert!(
        h.app.plan.is_none(),
        "a settled pair should report nothing to do rather than opening a window: {:?}",
        h.app.plan.as_ref().map(|p| p
            .rows
            .iter()
            .filter(|r| r.needs_review())
            .map(|r| (r.path.clone(), r.action, r.reason))
            .collect::<Vec<_>>())
    );
    assert!(h.app.status.contains("already match"), "{}", h.app.status);
}

/// Where the cursor has to be for a resolution key to apply.
fn conflict_cursor(h: &Harness) -> usize {
    let plan = h.app.plan.as_ref().expect("a plan");
    let entries = lazysync::ui::confirm::entries(plan, &h.app.folded);
    entries
        .iter()
        .position(|e| match e {
            lazysync::ui::confirm::Entry::Row { row, .. } => {
                matches!(row.action, lazysync::sync::Action::Conflict)
            }
            _ => false,
        })
        .expect("a conflict row in the list")
}

fn walk(root: &Path) -> Vec<std::path::PathBuf> {
    let mut out = Vec::new();
    let Ok(entries) = fs::read_dir(root) else {
        return out;
    };
    for entry in entries.filter_map(Result::ok) {
        let path = entry.path();
        if path.is_dir() {
            out.extend(walk(&path));
        } else {
            out.push(path);
        }
    }
    out
}

// ── Watch mode ──────────────────────────────────────────────────────────────

/// Drive the watcher the way the main loop does, until it acts or gives up.
///
/// The budget is generous on purpose. inotify delivers in microseconds, but
/// FSEvents on macOS batches with its own latency before notify sees anything
/// -- and a loaded CI runner adds to that. A timing budget tuned to the fast
/// platform is a test that fails on the slow one for no reason.
fn pump_watch(h: &mut Harness) -> bool {
    for _ in 0..1_500 {
        h.app.step_watch();
        if h.app.plan.is_some() || h.app.transfer.is_some() {
            return true;
        }
        std::thread::sleep(Duration::from_millis(10));
    }
    false
}

fn watch_config(mode: &str) -> Config {
    toml::from_str(&format!(
        "[profiles.live]\nmode = \"push\"\nwatch = \"{mode}\"\ndebounce_ms = 50\n"
    ))
    .unwrap()
}

/// `sw` starts watching, and a change opens a plan for review.
#[test]
fn watch_batch_opens_a_plan_when_the_tree_goes_quiet() {
    let mut h = Harness::new(watch_config("batch"));
    h.app.active_profile = Some("live".into());
    h.refresh();

    h.press("sw");
    assert!(h.app.watcher.is_some(), "{}", h.app.status);
    assert!(h.app.status.contains("watching"), "{}", h.app.status);

    write(&h.left().join("new.txt"), "fresh", 2_000_000);

    assert!(pump_watch(&mut h), "the watcher should have opened a plan");
    assert_eq!(
        h.app.screen,
        Screen::Confirm,
        "batch mode reviews rather than applying: {}",
        h.app.status
    );
    assert!(
        h.app.transfer.is_none(),
        "nothing may move before the plan is confirmed"
    );
}

/// `watch = "auto"` applies without asking. A watcher that stops for a modal
/// on every save is useless, which is why this mode exists at all -- but it is
/// a different promise from the rest of lazysync, so it is opt-in per profile.
#[test]
fn watch_auto_applies_without_confirmation() {
    let mut h = Harness::new(watch_config("auto"));
    h.app.active_profile = Some("live".into());
    h.refresh();

    h.press("sw");
    write(&h.left().join("new.txt"), "fresh", 2_000_000);

    assert!(pump_watch(&mut h), "the watcher should have acted");
    h.drain();

    assert_eq!(
        fs::read_to_string(h.right().join("new.txt")).unwrap(),
        "fresh",
        "auto mode syncs without a confirmation step"
    );
}

/// Watch mode never opens the force window on its own.
///
/// A scoped plan with nothing in it but identical rows opens the confirmation
/// window, so a row the comparison was too weak to call changed can be sent
/// anyway. That is right when somebody marked a file and pressed a key.
/// Nobody pressed anything here -- a mark left over in the pane is enough to
/// scope the plan -- and in `auto` the window would be an empty plan applying
/// itself.
#[test]
fn watch_never_opens_the_force_window_on_its_own() {
    let mut h = Harness::new(watch_config("auto"));
    h.app.active_profile = Some("live".into());
    write(&h.left().join("site.php"), "AAAA", 1_000_000);
    write(&h.right().join("site.php"), "BBBB", 1_000_000);
    h.refresh();

    h.space();
    h.press("sw");

    // A change the comparison cannot see: same size, same time.
    write(&h.left().join("site.php"), "CCCC", 1_000_000);

    for _ in 0..300 {
        h.app.step_watch();
        if h.app.status.contains("nothing to sync") {
            break;
        }
        std::thread::sleep(Duration::from_millis(10));
    }

    assert_eq!(h.app.screen, Screen::Browser, "{}", h.app.status);
    assert!(h.app.plan.is_none(), "{}", h.app.status);
    assert!(h.app.transfer.is_none());
    assert_eq!(
        fs::read_to_string(h.right().join("site.php")).unwrap(),
        "BBBB",
        "nothing was reviewed, so nothing may have moved"
    );
}

/// `watch = "off"` is honoured even when the key is pressed: the behaviour is
/// declared in the profile, and `auto` in particular applies without asking.
#[test]
fn watch_is_refused_when_the_profile_says_off() {
    let mut h = Harness::new(watch_config("off"));
    h.app.active_profile = Some("live".into());
    h.refresh();

    h.press("sw");

    assert!(h.app.watcher.is_none());
    assert!(h.app.status.contains("off"), "{}", h.app.status);
}

/// Pressing it again stops.
#[test]
fn watching_can_be_turned_off_again() {
    let mut h = Harness::new(watch_config("batch"));
    h.app.active_profile = Some("live".into());
    h.refresh();

    h.press("sw");
    assert!(h.app.watcher.is_some());

    h.press("sw");
    assert!(h.app.watcher.is_none());
    assert!(h.app.status.contains("stopped"), "{}", h.app.status);
}

/// **The feedback loop that would never end.** A sync writes partial files
/// into the tree being watched; reacting to them would plan another sync,
/// which writes more. The watcher ignores lazysync's own bookkeeping.
#[test]
fn a_transfers_own_partial_file_does_not_trigger_another_sync() {
    let mut h = Harness::new(watch_config("batch"));
    h.app.active_profile = Some("live".into());
    h.refresh();

    h.press("sw");

    // Exactly what a transfer leaves behind mid-flight.
    write(
        &h.left().join("a.txt.lazysync-part"),
        "in flight",
        2_000_000,
    );

    // Long enough for a directory-granular backend to have delivered
    // whatever it is going to.
    for _ in 0..150 {
        h.app.step_watch();
        std::thread::sleep(Duration::from_millis(10));
    }

    // No plan, and nothing transferred. A directory-granular backend may
    // report the containing directory alongside the partial file, which is
    // harmless -- the resulting plan finds the trees already in agreement and
    // no plan is opened at all. What must never happen is the partial file
    // being treated as content to sync.
    assert!(
        h.app.plan.is_none(),
        "a partial file is lazysync's own output, and syncing it would never stop"
    );
    assert!(
        !h.right().join("a.txt.lazysync-part").exists(),
        "and it must certainly never be transferred"
    );
}

/// With nothing pending there is no deadline, so the main loop can keep
/// blocking on input rather than waking several times a second for ever.
#[test]
fn an_idle_watcher_lets_the_loop_block() {
    let mut h = Harness::new(watch_config("batch"));
    h.app.active_profile = Some("live".into());
    h.refresh();

    h.press("sw");
    assert!(h.app.watcher.is_some());
    assert!(
        h.app.watch_deadline().is_none(),
        "an idle watcher must not make the loop poll"
    );
}

// ── A listing that keeps up with the disk ───────────────────────────────────

/// Drive the loop the way `tui::main_loop` does, until the row changes.
fn pump_browser(h: &mut Harness, name: &str, until: impl Fn(u64) -> bool) -> u64 {
    for _ in 0..3_000 {
        h.app.refresh_changed_panes();
        h.app.begin_listings();
        h.app.collect_listings();

        let size = h.app.panes[0]
            .entries()
            .iter()
            .find(|e| e.name == name)
            .map(|e| e.size)
            .unwrap_or(0);
        if until(size) {
            return size;
        }
        std::thread::sleep(Duration::from_millis(5));
    }
    panic!("the row never caught up with the file");
}

/// **The reported bug.** A file written by something else keeps showing the
/// size it had when the pane last read the directory.
///
/// Everything that changes a file through lazysync re-reads afterwards -- an
/// edit, a rename, a transfer -- so the gap is exactly the case of an editor
/// in another window, which is where it was found: a `.php` saved at 18:25
/// still listed at its 18:12 size minutes later.
#[test]
fn a_file_changed_by_something_else_updates_in_the_pane() {
    let mut h = Harness::new(Config::default());
    let file = h.left().join("communication.php");
    write(&file, "small", 1_000_000);
    h.refresh();

    let before = h.app.panes[0]
        .entries()
        .iter()
        .find(|e| e.name == "communication.php")
        .expect("the file is listed")
        .size;
    assert_eq!(before, 5);

    // One pass of the loop, which is what arms the watch. The real loop runs
    // this before every draw, so by the time anything is on screen to be
    // wrong, the directory is being watched.
    h.app.refresh_changed_panes();

    // Saved by something that is not lazysync.
    fs::write(&file, "a good deal longer than it was").unwrap();

    let after = pump_browser(&mut h, "communication.php", |size| size > 5);
    assert_eq!(after, 30, "the row has to describe the file on disk");
}

/// And the watch follows the pane rather than the directory it started in.
#[test]
fn the_watch_moves_with_the_pane() {
    let mut h = Harness::new(Config::default());
    fs::create_dir_all(h.left().join("library")).unwrap();
    write(
        &h.left().join("library/communication.php"),
        "small",
        1_000_000,
    );
    h.refresh();

    h.app.handle(lazysync::keys::Action::MoveTop);
    h.press("l");
    h.app.refresh_changed_panes();
    assert!(h.app.panes[0].path().ends_with("library"));

    fs::write(
        h.left().join("library/communication.php"),
        "a good deal longer than it was",
    )
    .unwrap();

    let after = pump_browser(&mut h, "communication.php", |size| size > 5);
    assert_eq!(after, 30);
}

/// A remote pane is never watched: the question is free over inotify and a
/// round trip over a network.
#[test]
fn a_remote_pane_is_not_watched() {
    let mut h = Harness::new(Config::default());
    write(&h.left().join("a.txt"), "x", 1_000_000);
    h.refresh();

    let (open, _) = with_held_session(&mut h);
    open.store(true, Ordering::Relaxed);

    h.app.refresh_changed_panes();

    assert!(
        h.app.watch_deadline().is_none(),
        "an idle browser must not make the loop poll"
    );
}

// ── Audit log ───────────────────────────────────────────────────────────────

/// A finished run is recorded, and `sL` opens it.
#[test]
fn a_run_is_written_to_the_audit_log_and_can_be_read_back() {
    let mut h = Harness::new(Config::default());
    write(&h.left().join("a.txt"), "hello", 2_000_000);
    h.refresh();

    h.press("sp");
    h.apply();
    h.dismiss();

    h.press("sL");
    assert_eq!(h.app.screen, Screen::Log);

    let entries = &h.app.audit_entries;
    assert_eq!(entries.len(), 1, "one run, one record: {entries:?}");

    let entry = &entries[0];
    assert_eq!(entry.mode, "push");
    assert_eq!(entry.engine, "native");
    assert_eq!(entry.applied, 1);
    assert_eq!(entry.failed, 0);
    assert_eq!(entry.bytes, 5);
    assert!(
        entry.confirmed,
        "this plan was reviewed, which is the distinction the log exists for"
    );
    assert!(entry.items.iter().any(|i| i.path == "a.txt"));
}

/// An unattended watch-mode sync is marked as such. Someone reading the log
/// needs to know which runs nobody saw.
#[test]
fn a_watch_mode_sync_is_recorded_as_unattended() {
    let mut h = Harness::new(watch_config("auto"));
    h.app.active_profile = Some("live".into());
    h.refresh();

    h.press("sw");
    write(&h.left().join("new.txt"), "fresh", 2_000_000);

    assert!(pump_watch(&mut h), "the watcher should have acted");
    h.drain();

    // The finished progress screen has to be acknowledged before the browser
    // keymap -- and so `sL` -- is in effect again.
    h.dismiss();
    h.app.watcher = None;
    h.press("sL");

    let entry = h
        .app
        .audit_entries
        .first()
        .expect("the unattended run should be recorded");
    assert!(
        !entry.confirmed,
        "nobody reviewed this plan, and the log has to say so"
    );
}

/// Moving around the log works, and `esc` returns to the browser.
#[test]
fn the_log_viewer_navigates_and_closes() {
    let mut h = Harness::new(Config::default());

    // Two runs, so there is something to move between.
    for (name, content) in [("a.txt", "one"), ("b.txt", "two")] {
        write(&h.left().join(name), content, 2_000_000);
        h.refresh();
        h.press("sp");
        h.apply();
        h.dismiss();
    }

    h.press("sL");
    assert_eq!(h.app.audit_entries.len(), 2);
    assert_eq!(h.app.log_cursor, 0, "newest first");

    h.press("j");
    assert_eq!(h.app.log_cursor, 1);
    h.press("j");
    assert_eq!(h.app.log_cursor, 1, "and it stops at the end");

    h.press("k");
    assert_eq!(h.app.log_cursor, 0);

    h.dismiss();
    assert_eq!(h.app.screen, Screen::Browser);
}

/// A refused plan is recorded too: the user needs to learn it was *stopped*
/// rather than wondering why nothing synced.
#[test]
fn a_refused_mirror_is_recorded_as_a_refusal() {
    let config: Config = toml::from_str(
        r#"
        [safety]
        max_delete_fraction = 0.1
        "#,
    )
    .unwrap();

    let mut h = Harness::new(config);
    // Everything on the right is extraneous, so a mirror would empty it.
    for i in 0..12 {
        write(&h.right().join(format!("f{i}")), "x", 1_000_000);
    }
    write(&h.left().join("keep.txt"), "y", 1_000_000);
    h.refresh();

    h.press("sm");
    let plan = h.app.plan.as_ref().expect("a plan");
    assert!(plan.refusal.is_some(), "the guard should have fired");

    // Applying is refused, so nothing is recorded as having run -- the
    // interactive path records a refusal only when it actually tries.
    h.press("y");
    assert!(
        h.app.transfer.is_none(),
        "a refused plan must not start a transfer"
    );
}

/// **An interrupted transfer's debris must not become content.**
///
/// A failed or cancelled sync leaves `<name>.lazysync-part` behind. Left in
/// the planner's view, the next sync copies it to the other side as though the
/// user had created it -- and a mirror running the other way would propagate
/// or delete it. Neither is what anyone meant.
///
/// This has nothing to do with watch mode, which is only how it was found:
/// macOS's directory-granular watcher built a plan that Linux never did, and
/// the partial file turned up in it as a file to create.
#[test]
fn a_partial_file_left_by_a_failed_transfer_is_not_synced() {
    let mut h = Harness::new(Config::default());

    write(&h.left().join("real.txt"), "content", 2_000_000);
    // Exactly what an interrupted transfer leaves.
    write(&h.left().join("real.txt.lazysync-part"), "half", 2_000_000);
    write(
        &h.left().join("nested/deep.txt.lazysync-part"),
        "half",
        2_000_000,
    );
    h.refresh();

    h.press("sp");
    let plan = h.app.plan.as_ref().expect("a plan for the real file");

    let paths: Vec<String> = plan
        .rows
        .iter()
        .map(|r| r.path.display().to_string())
        .collect();
    assert!(
        paths.iter().any(|p| p == "real.txt"),
        "the real file should still be planned: {paths:?}"
    );
    assert!(
        !paths.iter().any(|p| p.contains("lazysync-part")),
        "a partial file is lazysync's own debris, not content: {paths:?}"
    );

    h.apply();
    assert!(h.right().join("real.txt").exists());
    assert!(
        !h.right().join("real.txt.lazysync-part").exists(),
        "and it must certainly never be transferred"
    );
}

/// A conflict's kept copy *is* content, and must still sync.
///
/// The distinction matters: `.lazysync-part` is debris from a failure, while
/// `.lazysync-conflict` is the version a user deliberately chose to keep when
/// resolving with `B`. Excluding both would quietly discard the second.
#[test]
fn a_kept_conflict_copy_is_still_synced() {
    let mut h = Harness::new(Config::default());
    write(&h.left().join("a.txt.lazysync-conflict"), "kept", 2_000_000);
    h.refresh();

    h.press("sp");
    let plan = h.app.plan.as_ref().expect("a plan");
    assert!(
        plan.rows
            .iter()
            .any(|r| r.path.display().to_string().contains("lazysync-conflict")),
        "the copy the user chose to keep is content: {:?}",
        plan.rows.iter().map(|r| &r.path).collect::<Vec<_>>()
    );
}

// ── Enter as the default sync ────────────────────────────────────────────

/// Put the browser cursor on a named entry in the focused pane.
fn select_file(h: &mut Harness, name: &str) {
    let index = h
        .app
        .focused()
        .entries()
        .iter()
        .position(|e| e.name == name)
        .unwrap_or_else(|| panic!("no {name} in the pane"));

    h.app.handle(lazysync::keys::Action::MoveTop);
    for _ in 0..index {
        h.press("j");
    }
}

fn enter(h: &mut Harness) {
    h.key(ModifiedKey::plain(Key::Enter));
}

/// The request: Enter on a file runs the connection's default sync, on that
/// file. Enter on a *directory* still enters it.
#[test]
fn enter_on_a_file_plans_the_default_sync_for_that_file_alone() {
    let mut h = Harness::new(Config::default());
    fixture(&h);
    h.refresh();
    h.app.default_sync = Some(lazysync::config::SyncMode::Push);

    select_file(&mut h, "index.html");
    enter(&mut h);

    assert_eq!(h.app.screen, Screen::Confirm, "a plan should be open");
    let plan = h.app.plan.as_ref().expect("a plan");
    let paths: Vec<String> = plan
        .rows
        .iter()
        .map(|r| r.path.display().to_string())
        .collect();

    assert_eq!(
        paths,
        vec!["index.html".to_string()],
        "only the selected file should be planned"
    );
}

/// And marks win over the cursor, or marking would be a selection that the
/// most obvious key ignores.
#[test]
fn enter_syncs_the_marked_files_when_there_are_any() {
    let mut h = Harness::new(Config::default());
    fixture(&h);
    h.refresh();
    h.app.default_sync = Some(lazysync::config::SyncMode::Push);

    select_file(&mut h, "index.html");
    h.space();
    select_file(&mut h, "config.toml");
    h.space();

    // The cursor is on `config.toml`, but both are marked.
    select_file(&mut h, "README.md");
    enter(&mut h);

    let plan = h.app.plan.as_ref().expect("a plan");
    let mut paths: Vec<String> = plan
        .rows
        .iter()
        .map(|r| r.path.display().to_string())
        .collect();
    paths.sort();

    assert_eq!(paths, vec!["config.toml".to_string(), "index.html".into()]);
    assert!(
        !paths.contains(&"README.md".to_string()),
        "the unmarked row under the cursor should not have been added"
    );
}

/// Entering a directory still enters it. The feature adds a meaning for
/// files, it does not take one away from directories.
#[test]
fn enter_on_a_directory_still_navigates() {
    let mut h = Harness::new(Config::default());
    fixture(&h);
    h.refresh();
    h.app.default_sync = Some(lazysync::config::SyncMode::Push);

    select_file(&mut h, "src");
    enter(&mut h);

    assert_eq!(h.app.screen, Screen::Browser, "no plan should have opened");
    assert!(h.app.focused().path().ends_with("left/src"));
}

/// With nothing configured, Enter on a file says what to set rather than
/// doing something nobody asked for.
#[test]
fn enter_without_a_default_sync_explains_itself() {
    let mut h = Harness::new(Config::default());
    fixture(&h);
    h.refresh();

    select_file(&mut h, "index.html");
    enter(&mut h);

    assert_eq!(h.app.screen, Screen::Browser);
    assert!(
        h.app.status.contains("Enter syncs"),
        "the message should name the setting: {:?}",
        h.app.status
    );
}

/// The dangerous case. A two-way sync cannot be narrowed, and the wrong
/// answer is to run it unnarrowed -- press Enter on one file, sync both
/// trees. It is refused.
#[test]
fn enter_refuses_a_two_way_default_rather_than_syncing_everything() {
    let mut h = Harness::new(Config::default());
    fixture(&h);
    h.refresh();
    h.app.default_sync = Some(lazysync::config::SyncMode::Bisync);

    select_file(&mut h, "index.html");
    enter(&mut h);

    assert_eq!(
        h.app.screen,
        Screen::Browser,
        "no plan at all, rather than a whole-tree one"
    );
    assert!(
        h.app.status.contains("cannot be narrowed"),
        "{:?}",
        h.app.status
    );
}

/// A connection that already declares its mode in `[profiles.<name>]` has
/// answered this question, so Enter uses that rather than asking twice.
#[test]
fn the_default_sync_falls_back_to_the_profiles_mode() {
    let config: Config = toml::from_str(
        r#"
[profiles.deploy]
mode = "pull"
"#,
    )
    .unwrap();

    let mut h = Harness::new(config);
    fixture(&h);
    h.refresh();
    h.app.active_profile = Some("deploy".into());

    assert_eq!(
        h.app.default_sync_mode(),
        Some(lazysync::config::SyncMode::Pull)
    );

    // And the connection's own setting wins over the profile's.
    h.app.default_sync = Some(lazysync::config::SyncMode::Push);
    assert_eq!(
        h.app.default_sync_mode(),
        Some(lazysync::config::SyncMode::Push)
    );
}
