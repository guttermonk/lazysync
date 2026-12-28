//! Taking, listing, restoring and deleting archives.
//!
//! Driven through the real keymap like `tests/connections.rs`: a press goes
//! through `Dispatcher`, comes out as an `Action`, and `App` decides what it
//! does -- so these cover the wiring between keys, screens and the store as
//! well as the behaviour.
//!
//! `[archive] dir` points the store at a temporary directory, so no test can
//! read or write the real one. Everything here is local; archiving a remote
//! pane is refused, and the refusal has a test of its own.

use std::{
    fs,
    os::unix::fs::MetadataExt,
    path::{Path, PathBuf},
    sync::Mutex,
    time::Duration,
};

use lazysync::{
    app::{App, Overlay, Screen},
    bookmarks::Bookmark,
    config::Config,
    connection::{Protocol, Target},
    event::{Dispatch, Dispatcher},
    keys::{Key, ModifiedKey},
    sync::{audit, plan::Action as PlanAction},
    vfs::{Entry, LocalFs, Vfs, VfsError, WriteMetadata},
};
use tempfile::TempDir;

/// `LAZYSYNC_DEV_STATE_DIR` and `LAZYSYNC_DEV_CONFIG_DIR` are process-wide, so
/// the tests take turns -- the same arrangement, for the same reason, as
/// `tests/connections.rs`. Without it two tests share one audit log and each
/// reads the other's runs.
///
/// The config override matters as much as the state one here: the archive
/// list reads every store any *saved bookmark* names, so a test without it
/// would be reading the real `bookmarks.toml` -- and a test that saves one
/// would be writing to it.
static STATE_DIR: Mutex<()> = Mutex::new(());

struct Harness {
    app: App,
    dispatcher: Dispatcher,
    dir: TempDir,
    _guard: std::sync::MutexGuard<'static, ()>,
}

impl Harness {
    /// Two local panes, the left one on a small site tree.
    fn new() -> Self {
        let guard = STATE_DIR.lock().unwrap_or_else(|e| e.into_inner());
        let dir = tempfile::tempdir().unwrap();
        let site = dir.path().join("site");
        fs::create_dir_all(site.join("css")).unwrap();
        fs::write(site.join("index.html"), "<h1>hello</h1>").unwrap();
        fs::write(site.join("css/site.css"), "body{}").unwrap();

        // Aged a minute, because a tree written in the same second as its
        // first archive is deliberately not shareable -- see
        // `archive::write::unchanged`. A real site is not written the
        // millisecond before you archive it, and a fixture that is makes
        // every sharing test a race against the clock.
        for file in ["index.html", "css/site.css"] {
            backdate(&site.join(file), 60);
        }

        let mut config = Config::default();
        config.archive.dir = dir.path().join("archives");
        // SAFETY: the mutex above makes this the only thread touching these
        // for the lifetime of the harness.
        unsafe { std::env::set_var("LAZYSYNC_DEV_STATE_DIR", dir.path().join("state")) };
        unsafe { std::env::set_var("LAZYSYNC_DEV_CONFIG_DIR", dir.path().join("config")) };
        fs::create_dir_all(dir.path().join("config")).unwrap();

        let right = dir.path().join("elsewhere");
        fs::create_dir_all(&right).unwrap();

        let app = App::new(config, site, right).unwrap();
        Self {
            app,
            dispatcher: Dispatcher::new(Duration::from_millis(500)),
            dir,
            _guard: guard,
        }
    }

    fn site(&self) -> PathBuf {
        self.dir.path().join("site")
    }

    fn store(&self) -> PathBuf {
        self.dir.path().join("archives")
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

    fn enter(&mut self) {
        self.key(ModifiedKey::plain(Key::Enter));
    }

    fn esc(&mut self) {
        self.key(ModifiedKey::plain(Key::Esc));
    }

    /// Take an archive with a note, the way a user does: `sa`, type, Enter.
    ///
    /// `sa` opens the archive screen with the question on it, and the answer
    /// leaves you there with the new archive selected -- so this ends with
    /// Esc, which is how a user gets back to the browser they pressed it in.
    fn archive(&mut self, note: &str) {
        self.press("sa");
        assert!(
            matches!(self.app.overlay, Overlay::Prompt(_)),
            "sa should ask for the note first: {}",
            self.app.status
        );
        assert_eq!(
            self.app.screen,
            Screen::Archives,
            "and should ask it with the other notes in view"
        );

        self.press(note);
        self.enter();
        // Two local panes, so the walk runs inline rather than on a thread --
        // see `App::start_walk`. There is nothing to wait for.
        assert!(
            !self.app.planning_in_flight(),
            "a local walk should be finished by the time the key returns"
        );
        assert_eq!(
            self.app.screen,
            Screen::Archives,
            "the answer is shown where it was asked for: {}",
            self.app.status
        );

        self.esc();
    }

    /// Open a bookmark, as the connection list does.
    fn open(&mut self, bookmark: &Bookmark) {
        self.app.begin_open(bookmark);
        assert_eq!(
            self.app.screen,
            Screen::Browser,
            "a local bookmark opens straight into the browser: {}",
            self.app.status
        );
    }

    /// A `local` bookmark on the site, optionally with its own store.
    fn local_bookmark(&self, name: &str, archive_dir: Option<PathBuf>) -> Bookmark {
        let mut bookmark = Bookmark::from_target(name, &Target::new(Protocol::Local, ""));
        bookmark.local_path = Some(self.site());
        bookmark.remote_path = Some(self.dir.path().join("elsewhere"));
        bookmark.archive_dir = archive_dir;
        bookmark
    }

    fn archives(&self) -> Vec<lazysync::archive::Meta> {
        lazysync::archive::Store::new(self.store()).list()
    }
}

/// The case the feature was built for: a copy taken before a risky change,
/// with a note that still says what it was weeks later.
#[test]
fn an_archive_keeps_the_tree_and_the_note() {
    let mut h = Harness::new();
    h.archive("pre-responsive design");

    let archives = h.archives();
    assert_eq!(archives.len(), 1, "{}", h.app.status);

    let meta = &archives[0];
    assert_eq!(meta.note, "pre-responsive design");
    assert_eq!(meta.root, h.site());
    assert_eq!(meta.files, 2);
    assert!(meta.complete);

    let tree = h.store().join(&meta.id).join("tree");
    assert_eq!(
        fs::read_to_string(tree.join("index.html")).unwrap(),
        "<h1>hello</h1>"
    );
    // The bookkeeping is beside the copy, never inside it, or a restore would
    // write lazysync's own file into the user's tree.
    assert!(!tree.join("meta.json").exists());
    assert!(h.store().join(&meta.id).join("meta.json").is_file());
}

/// An empty note is accepted rather than demanded. The moment you take an
/// archive is the moment before a risky change, which is the worst time to
/// insist on prose.
#[test]
fn an_archive_without_a_note_is_still_taken() {
    let mut h = Harness::new();
    h.press("sa");
    h.enter();

    let archives = h.archives();
    assert_eq!(archives.len(), 1);
    assert_eq!(archives[0].note, "");
    assert!(archives[0].summary().contains("(no note)"));
}

/// Thirteen near-identical trees must not cost thirteen trees.
#[test]
fn a_second_archive_shares_what_has_not_changed() {
    let mut h = Harness::new();
    h.archive("before");

    fs::write(h.site().join("index.html"), "<h1>after</h1>").unwrap();
    h.archive("after");

    let archives = h.archives();
    assert_eq!(archives.len(), 2);

    let newest = h.store().join(&archives[0].id).join("tree");
    let oldest = h.store().join(&archives[1].id).join("tree");

    assert_eq!(
        archives[0].linked, 1,
        "the css did not change, so it is shared"
    );
    assert_eq!(
        fs::metadata(newest.join("css/site.css")).unwrap().ino(),
        fs::metadata(oldest.join("css/site.css")).unwrap().ino()
    );
    assert_eq!(
        fs::read_to_string(oldest.join("index.html")).unwrap(),
        "<h1>hello</h1>",
        "the older archive must still hold what it held"
    );
}

/// The note is editable, which is the whole complaint about encoding it in a
/// folder name -- and correcting it must not move the archive.
#[test]
fn a_note_can_be_corrected_without_moving_the_archive() {
    let mut h = Harness::new();
    h.archive("before the rewrite");

    h.press("sA");
    assert_eq!(h.app.screen, Screen::Archives);
    let id = h.app.selected_archive().unwrap().id.clone();

    h.press("r");
    assert!(matches!(h.app.overlay, Overlay::Prompt(_)));
    // The prompt opens pre-filled, so a correction is an edit rather than a
    // retype. Clear it the way a user would.
    for _ in 0..40 {
        h.key(ModifiedKey::plain(Key::Backspace));
    }
    h.press("pre-responsive design");
    h.enter();

    let archives = h.archives();
    assert_eq!(archives[0].id, id, "the id is the moment, not the note");
    assert_eq!(archives[0].note, "pre-responsive design");
}

/// Restoring is a plan, so it is reviewed before anything moves -- and the
/// additive one does not delete what the archive never knew about.
#[test]
fn restoring_plans_rather_than_overwriting_on_the_spot() {
    let mut h = Harness::new();
    h.archive("before");

    fs::write(h.site().join("index.html"), "<h1>changed</h1>").unwrap();
    fs::remove_file(h.site().join("css/site.css")).unwrap();
    fs::write(h.site().join("new.html"), "added since").unwrap();

    h.press("sA");
    h.enter();

    assert_eq!(h.app.screen, Screen::Confirm, "{}", h.app.status);
    let plan = h.app.plan.as_ref().expect("a restore builds a plan");

    let actions: Vec<PlanAction> = plan.rows.iter().map(|row| row.action).collect();
    assert!(
        actions.contains(&PlanAction::Create),
        "the deleted file comes back: {actions:?}"
    );
    assert!(
        actions.contains(&PlanAction::Overwrite),
        "the changed file is an overwrite: {actions:?}"
    );
    assert!(
        !actions.contains(&PlanAction::Delete),
        "a plain restore deletes nothing: {actions:?}"
    );

    // Nothing has moved yet: the plan is the dry run.
    assert_eq!(
        fs::read_to_string(h.site().join("index.html")).unwrap(),
        "<h1>changed</h1>"
    );
    assert!(h.site().join("new.html").exists());
}

/// The second restore is the one that deletes, which is why it is on a
/// capital and says so in its label.
#[test]
fn restoring_exactly_plans_the_deletions_too() {
    let mut h = Harness::new();
    h.archive("before");
    fs::write(h.site().join("new.html"), "added since").unwrap();

    h.press("sA");
    h.press("X");

    assert_eq!(h.app.screen, Screen::Confirm, "{}", h.app.status);
    let plan = h.app.plan.as_ref().unwrap();
    let deleted: Vec<_> = plan
        .rows
        .iter()
        .filter(|row| row.action == PlanAction::Delete)
        .map(|row| row.path.display().to_string())
        .collect();

    assert_eq!(deleted, vec!["new.html".to_string()], "{plan:?}");
}

/// A restore opens the archive in the other pane, because the roots a plan is
/// applied against are the panes' roots -- see `App::restore_archive`.
#[test]
fn a_restore_puts_the_archive_in_the_other_pane() {
    let mut h = Harness::new();
    h.archive("before");

    h.press("sA");
    let id = h.app.selected_archive().unwrap().id.clone();
    h.enter();

    assert_eq!(h.app.panes[0].path(), h.site(), "the tree being restored");
    assert_eq!(
        h.app.panes[1].path(),
        h.store().join(&id).join("tree"),
        "and the archive it is coming from"
    );
    assert_eq!(h.app.panes[1].vfs.scheme(), "local");
}

/// Applying a restore is the normal transfer path, so the tree ends up as the
/// archive had it.
#[test]
fn applying_a_restore_puts_the_files_back() {
    let mut h = Harness::new();
    h.archive("before");

    fs::write(h.site().join("index.html"), "<h1>changed</h1>").unwrap();
    fs::remove_file(h.site().join("css/site.css")).unwrap();

    h.press("sA");
    h.enter();
    h.press("y");

    // The queue is stepped by the main loop a chunk at a time; this test owns
    // the loop, so it steps it until there is nothing left.
    for _ in 0..200 {
        if !h.app.transfer_is_active() {
            break;
        }
        h.app.step_transfer();
    }

    assert_eq!(
        fs::read_to_string(h.site().join("index.html")).unwrap(),
        "<h1>hello</h1>",
        "the archived version is back: {}",
        h.app.status
    );
    assert_eq!(
        fs::read_to_string(h.site().join("css/site.css")).unwrap(),
        "body{}"
    );
    // The trap this feature nearly shipped with: archives were left
    // read-only to protect the inodes they share, a restore preserves the
    // mode it reads like every other sync, and so a restored site came back
    // as `0444` -- recovered and uneditable. `archive.read_only` is off by
    // default for that reason; see `config::Archive::read_only`.
    let mode = fs::metadata(h.site().join("index.html")).unwrap().mode();
    assert_eq!(
        mode & 0o200,
        0o200,
        "a restored file has to be writable: {mode:o}"
    );

    // And the log says it was a restore rather than the pull it mechanically
    // was, naming the archive it came from.
    let entries = audit::recent(10);
    assert!(
        entries
            .iter()
            .any(|entry| entry.mode.starts_with("restore from ")),
        "{:?}",
        entries.iter().map(|e| e.mode.clone()).collect::<Vec<_>>()
    );
}

/// Deleting takes the copy and the note in one call, and says so in the log.
#[test]
fn deleting_an_archive_asks_first_and_then_removes_everything() {
    let mut h = Harness::new();
    h.archive("pre-responsive design");

    h.press("sA");
    let id = h.app.selected_archive().unwrap().id.clone();

    h.press("dd");
    assert!(
        matches!(h.app.overlay, Overlay::Question(_)),
        "a delete must ask"
    );
    // The dialog opens on "no", so answering with Enter cannot be what
    // destroys an archive.
    h.enter();
    assert!(h.store().join(&id).exists(), "no means no");

    h.press("dd");
    h.press("y");

    assert!(!h.store().join(&id).exists(), "{}", h.app.status);
    assert!(h.archives().is_empty());

    let entries = audit::recent(10);
    let deletion = entries
        .iter()
        .find(|entry| entry.mode == "archive delete")
        .expect("the deletion is recorded");
    assert!(
        deletion
            .items
            .iter()
            .any(|item| item.detail.as_deref() == Some("pre-responsive design")),
        "the note is written down where the copy no longer is: {deletion:?}"
    );
}

/// An unfinished archive is the remains of a stopped run, not a smaller
/// archive, so it cannot be restored -- and it says why.
#[test]
fn an_incomplete_archive_is_refused_for_restore_and_can_be_deleted() {
    let mut h = Harness::new();
    h.archive("good");

    // Planted by hand, which is the case the `complete` flag exists for: a
    // crash leaves one behind and nothing gets the chance to tidy up.
    let store = lazysync::archive::Store::new(h.store());
    let debris = store
        .begin(&h.site(), "interrupted", chrono::Utc::now())
        .unwrap();

    h.press("sA");
    // Newest first, so the debris is under the cursor.
    assert_eq!(h.app.selected_archive().unwrap().id, debris.id);

    h.enter();
    assert_eq!(h.app.screen, Screen::Archives, "it must not plan anything");
    assert!(h.app.status.contains("never finished"), "{}", h.app.status);

    h.press("dd");
    h.press("y");
    assert!(!h.store().join(&debris.id).exists());
}

/// A remote tree is refused by name rather than failing half way through a
/// download nobody asked for.
#[test]
fn a_remote_pane_is_refused_with_a_reason() {
    let mut h = Harness::new();

    h.app.panes[1].replace_vfs(Box::new(Remote::new()));
    h.app.focus = 1;

    h.press("sa");

    assert!(
        matches!(h.app.overlay, Overlay::None),
        "it must not ask for a note it cannot use"
    );
    assert!(
        h.app.status.contains("only local trees"),
        "{}",
        h.app.status
    );
    assert!(h.archives().is_empty());
}

/// The store inside the tree would copy every earlier archive into the newest
/// one, and double in size on every run.
#[test]
fn a_store_inside_the_tree_is_refused() {
    let guard = STATE_DIR.lock().unwrap_or_else(|e| e.into_inner());
    let dir = tempfile::tempdir().unwrap();
    let site = dir.path().join("site");
    fs::create_dir_all(&site).unwrap();
    fs::write(site.join("index.html"), "hi").unwrap();

    let mut config = Config::default();
    config.archive.dir = site.join(".archives");
    unsafe { std::env::set_var("LAZYSYNC_DEV_STATE_DIR", dir.path().join("state")) };
    unsafe { std::env::set_var("LAZYSYNC_DEV_CONFIG_DIR", dir.path().join("config")) };
    fs::create_dir_all(dir.path().join("config")).unwrap();

    let mut h = Harness {
        app: App::new(config, site, dir.path().to_path_buf()).unwrap(),
        dispatcher: Dispatcher::new(Duration::from_millis(500)),
        dir,
        _guard: guard,
    };

    h.press("sa");
    assert!(matches!(h.app.overlay, Overlay::None));
    assert!(
        h.app.status.contains("inside this tree"),
        "{}",
        h.app.status
    );
}

/// Esc leaves the screen the way it leaves every other one.
#[test]
fn the_archive_list_closes_back_to_the_browser() {
    let mut h = Harness::new();
    h.press("sA");
    assert_eq!(h.app.screen, Screen::Archives);

    h.esc();
    assert_eq!(h.app.screen, Screen::Browser);
}

/// Push a file's mtime back, so "older than the last archive" can be arranged
/// without waiting for a clock.
fn backdate(path: &Path, seconds: u64) {
    let then = std::time::SystemTime::now() - Duration::from_secs(seconds);
    fs::File::options()
        .write(true)
        .open(path)
        .unwrap()
        .set_times(fs::FileTimes::new().set_modified(then))
        .unwrap();
}

/// A backend that is local underneath and says it is not.
///
/// The refusals being tested are decided by `Vfs::scheme` and
/// `Vfs::has_session`, so a real server would prove nothing a stand-in does
/// not -- and a test that needed one would be a test that silently skipped
/// wherever `sshd` is absent. See `tests/sync.rs`, which uses the same shape
/// for the stop-key tests.
struct Remote {
    inner: LocalFs,
}

impl Remote {
    fn new() -> Self {
        Self {
            inner: LocalFs::new(),
        }
    }
}

impl Vfs for Remote {
    fn scheme(&self) -> &str {
        "sftp"
    }
    fn has_session(&self) -> bool {
        true
    }
    fn naming(&self) -> lazysync::vfs::Naming {
        lazysync::vfs::Naming::Remote("box.example.com".into())
    }
    fn capabilities(&self) -> lazysync::vfs::Capabilities {
        self.inner.capabilities()
    }
    fn list(&mut self, path: &Path) -> Result<Vec<Entry>, VfsError> {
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

/// A restore needs the right-hand pane, and a live connection is not
/// something lazysync closes on the user's behalf.
#[test]
fn a_restore_is_refused_while_a_connection_is_open() {
    let mut h = Harness::new();
    h.archive("before");

    h.app.panes[1].replace_vfs(Box::new(Remote::new()));

    h.press("sA");
    h.enter();

    assert_eq!(h.app.screen, Screen::Archives, "nothing was planned");
    assert!(
        h.app.status.contains("close the connection"),
        "{}",
        h.app.status
    );
    assert_eq!(
        h.app.panes[1].vfs.scheme(),
        "sftp",
        "and the connection is still there"
    );
}

/// A restore that was planned and then cancelled must not colour the next
/// ordinary sync. The log reads the plan's own source root rather than a
/// remembered flag, which is what makes that impossible rather than unlikely.
#[test]
fn a_cancelled_restore_does_not_label_the_next_sync() {
    let mut h = Harness::new();
    h.archive("before");
    // Something for the restore to have to do: with the tree and the archive
    // identical there is no plan, and the window never opens.
    fs::write(h.site().join("index.html"), "<h1>changed</h1>").unwrap();

    h.press("sA");
    h.enter();
    assert_eq!(h.app.screen, Screen::Confirm, "{}", h.app.status);
    // `n` answers no in the confirmation window.
    h.press("n");

    // An ordinary push between the two panes, which are now the tree and the
    // archive -- the direction does not matter, only how it is filed.
    h.press("sp");
    h.press("y");
    for _ in 0..200 {
        if !h.app.transfer_is_active() {
            break;
        }
        h.app.step_transfer();
    }

    let modes: Vec<String> = audit::recent(10).iter().map(|e| e.mode.clone()).collect();
    assert!(
        modes.iter().any(|mode| mode == "push"),
        "the push is recorded as a push: {modes:?}"
    );
    assert!(
        !modes.iter().any(|mode| mode.starts_with("restore")),
        "nothing was restored: {modes:?}"
    );
}

/// A copy that could read nothing is not an archive of nothing. The tree went
/// away between the key and the note here, which is the race; a full disk or
/// an unreadable root arrive at the same place.
#[test]
fn an_archive_that_took_nothing_is_not_left_behind() {
    let mut h = Harness::new();

    h.press("sa");
    fs::remove_dir_all(h.site()).unwrap();
    h.press("gone");
    h.enter();

    assert!(h.app.status.contains("was not taken"), "{}", h.app.status);
    assert!(
        h.archives().is_empty(),
        "an archive with nothing in it must not be offered as a restore point"
    );
}

/// The screen draws, at a realistic size and at a cramped one.
///
/// A list with a bordered body, a seven-line detail panel and a footer is
/// four fixed heights in a column, which is the arrangement that panics on a
/// terminal smaller than the sum of them if anything is assumed rather than
/// constrained.
#[test]
fn the_archive_list_renders() {
    use ratatui::{backend::TestBackend, Terminal};

    let mut h = Harness::new();
    h.archive("pre-responsive design");
    h.press("sA");

    for (width, height) in [(110, 24), (40, 8)] {
        let mut terminal = Terminal::new(TestBackend::new(width, height)).unwrap();
        terminal
            .draw(|frame| lazysync::ui::draw(frame, &mut h.app))
            .unwrap();

        let buffer = terminal.backend().buffer().clone();
        let screen: String = (0..buffer.area.height)
            .map(|y| {
                (0..buffer.area.width)
                    .map(|x| buffer[(x, y)].symbol())
                    .collect::<String>()
            })
            .collect::<Vec<_>>()
            .join("\n");

        assert!(
            screen.contains("Archives"),
            "{width}x{height} must say what it is:\n{screen}"
        );
        if width > 60 {
            assert!(
                screen.contains("pre-responsive design"),
                "the note is the row:\n{screen}"
            );
            assert!(
                screen.contains("restore"),
                "the footer names the keys:\n{screen}"
            );
        }
    }
}

/// A bookmark can name its own store, for the tree worth keeping somewhere
/// else -- a bigger disk, or one that is backed up.
#[test]
fn a_bookmark_can_name_its_own_archive_store() {
    let mut h = Harness::new();
    let elsewhere = h.dir.path().join("elsewhere-archives");

    let bookmark = h.local_bookmark("site", Some(elsewhere.clone()));
    h.open(&bookmark);

    h.archive("kept elsewhere");

    assert!(
        lazysync::archive::Store::new(elsewhere.clone())
            .list()
            .iter()
            .any(|meta| meta.note == "kept elsewhere"),
        "the override decides where the copy goes"
    );
    assert!(
        h.archives().is_empty(),
        "and the default store is left alone"
    );
}

/// A split store is only safe if the list reads all of them: an archive that
/// is invisible unless the right connection happens to be open cannot be told
/// apart from one that was lost.
#[test]
fn the_list_reads_every_store_a_bookmark_names() {
    let mut h = Harness::new();
    let elsewhere = h.dir.path().join("elsewhere-archives");

    let elsewhere_bookmark = h.local_bookmark("site", Some(elsewhere.clone()));
    // Saved, because what makes the other store visible is that *some*
    // bookmark names it -- not that it is the one in front of you.
    h.app.store.upsert(elsewhere_bookmark.clone());
    h.app.store.save_default().unwrap();

    h.open(&elsewhere_bookmark);
    h.archive("over there");

    // A connection that names no store, which is how the override is left
    // behind: you leave one by opening another.
    let plain = h.local_bookmark("plain", None);
    h.open(&plain);
    h.archive("over here");
    h.press("sA");

    let listed: Vec<String> = h
        .app
        .archives
        .iter()
        .map(|meta| meta.note.clone())
        .collect();
    assert!(listed.contains(&"over here".to_string()), "{listed:?}");
    assert!(
        listed.contains(&"over there".to_string()),
        "an archive in a bookmark's store must still be findable: {listed:?}"
    );
}

/// And the actions act on the store the archive actually came from, rather
/// than on the one a new archive would go into.
#[test]
fn deleting_reaches_into_the_store_the_archive_came_from() {
    let mut h = Harness::new();
    let elsewhere = h.dir.path().join("elsewhere-archives");

    let elsewhere_bookmark = h.local_bookmark("site", Some(elsewhere.clone()));
    h.app.store.upsert(elsewhere_bookmark.clone());
    h.app.store.save_default().unwrap();

    h.open(&elsewhere_bookmark);
    h.archive("over there");
    h.open(&h.local_bookmark("plain", None));
    h.archive("over here");

    h.press("sA");
    // Newest first, so "over here" leads; step onto the one in the other
    // store.
    h.press("j");
    let selected = h.app.selected_archive().unwrap().clone();
    assert_eq!(selected.note, "over there");
    assert_eq!(selected.store, elsewhere);

    h.press("dd");
    h.press("y");

    assert!(!elsewhere.join(&selected.id).exists(), "{}", h.app.status);
    assert_eq!(h.archives().len(), 1, "and the other store is untouched");
}

/// The note is written on the archive screen, in a box the width of the
/// terminal, with the existing notes above it.
///
/// It began on the status line, where the label -- `note for the archive of
/// <root>` -- took most of the row before a character was typed, and what ran
/// past the right edge could not be read back.
#[test]
fn the_note_is_written_in_a_box_with_the_other_notes_in_view() {
    use ratatui::{backend::TestBackend, Terminal};

    let mut h = Harness::new();
    h.archive("pre-responsive design");

    h.press("sa");
    let long = "the redesign that moved the nav into a drawer and broke the footer";
    h.press(long);

    let mut terminal = Terminal::new(TestBackend::new(110, 24)).unwrap();
    terminal
        .draw(|frame| lazysync::ui::draw(frame, &mut h.app))
        .unwrap();
    let buffer = terminal.backend().buffer().clone();
    let screen: String = (0..buffer.area.height)
        .map(|y| {
            (0..buffer.area.width)
                .map(|x| buffer[(x, y)].symbol())
                .collect::<String>()
        })
        .collect::<Vec<_>>()
        .join("\n");

    assert!(
        screen.contains(long),
        "a 66-character note has to be visible in full at this width:\n{screen}"
    );
    assert!(
        screen.contains("pre-responsive design"),
        "and the note from last time is what you write this one against:\n{screen}"
    );
    assert!(
        !screen.contains("note for the archive of"),
        "the status-line label is not what asks any more:\n{screen}"
    );
}

/// Declining to name one puts you back where you pressed the key.
#[test]
fn cancelling_the_note_returns_to_the_browser() {
    let mut h = Harness::new();

    h.press("sa");
    assert_eq!(h.app.screen, Screen::Archives);
    h.esc();

    assert_eq!(h.app.screen, Screen::Browser);
    assert!(h.archives().is_empty(), "and nothing was taken");
}

/// A note longer than the box scrolls with the caret, so the end of a long
/// one is readable while it is being typed.
#[test]
fn a_note_longer_than_the_box_scrolls_rather_than_clipping() {
    use ratatui::{backend::TestBackend, Terminal};

    let mut h = Harness::new();
    h.press("sa");
    let long: String = std::iter::repeat_n("one two three four five ", 8).collect();
    h.press(&long);

    let mut terminal = Terminal::new(TestBackend::new(60, 16)).unwrap();
    terminal
        .draw(|frame| lazysync::ui::draw(frame, &mut h.app))
        .unwrap();
    let buffer = terminal.backend().buffer().clone();
    let screen: String = (0..buffer.area.height)
        .map(|y| {
            (0..buffer.area.width)
                .map(|x| buffer[(x, y)].symbol())
                .collect::<String>()
        })
        .collect::<Vec<_>>()
        .join("\n");

    // The tail is what you are looking at while you type, and the caret has
    // to be in view with it.
    assert!(
        screen.contains("four five"),
        "the end of the note must be on screen:\n{screen}"
    );
}

/// The delete confirmation names the archive, its note and its size, which is
/// more than fits on one line. It has to wrap rather than run off the screen.
#[test]
fn the_delete_question_wraps_instead_of_running_off_the_screen() {
    use ratatui::{backend::TestBackend, Terminal};

    let mut h = Harness::new();
    h.archive("Mobile responsive design 1st release");

    h.press("sA");
    h.press("dd");

    let mut terminal = Terminal::new(TestBackend::new(100, 24)).unwrap();
    terminal
        .draw(|frame| lazysync::ui::draw(frame, &mut h.app))
        .unwrap();
    let buffer = terminal.backend().buffer().clone();
    let screen: String = (0..buffer.area.height)
        .map(|y| {
            (0..buffer.area.width)
                .map(|x| buffer[(x, y)].symbol())
                .collect::<String>()
        })
        .collect::<Vec<_>>()
        .join("\n");

    // The end of the sentence is the half that says it cannot be undone, and
    // it was the half being cut off.
    assert!(
        screen.contains("undone"),
        "the whole question has to be readable:\n{screen}"
    );
    assert!(
        screen.contains("Mobile responsive design 1st release"),
        "including which archive it is:\n{screen}"
    );
}
