//! Paths a plan must not write or remove, from both places they come from.
//!
//! `[safety] protect` in `config.toml` is the floor, and a bookmark's own
//! `protect` adds to it for as long as that connection is open. The unit
//! tests in `sync::safety` cover the matching; these cover the wiring --
//! that the two lists combine rather than replace, and that the connection's
//! half goes away when the connection does.
//!
//! Driven through `App` with two local panes, where the walk runs inline, so
//! a plan is finished by the time the key returns.

use std::{fs, path::PathBuf, sync::Mutex, time::Duration};

use lazysync::{
    app::{App, Overlay, Screen},
    bookmarks::Bookmark,
    config::Config,
    connection::{Protocol, Target},
    event::{Dispatch, Dispatcher},
    keys::{Key, ModifiedKey},
};
use tempfile::TempDir;

/// `LAZYSYNC_DEV_STATE_DIR` and `LAZYSYNC_DEV_CONFIG_DIR` are process-wide,
/// so these take turns -- the same arrangement as `tests/archives.rs`.
static STATE_DIR: Mutex<()> = Mutex::new(());

struct Harness {
    app: App,
    dispatcher: Dispatcher,
    dir: TempDir,
    _guard: std::sync::MutexGuard<'static, ()>,
}

impl Harness {
    /// A sandbox tree on the left and the site it deploys to on the right,
    /// with the two files this feature exists for: one the server owns and
    /// one that differs on purpose.
    fn new(protect: &[&str]) -> Self {
        let guard = STATE_DIR.lock().unwrap_or_else(|e| e.into_inner());
        let dir = tempfile::tempdir().unwrap();

        let sandbox = dir.path().join("sandbox");
        let site = dir.path().join("site");
        for root in [&sandbox, &site] {
            fs::create_dir_all(root.join("config")).unwrap();
            fs::write(root.join("index.html"), "<h1>hello</h1>").unwrap();
        }
        fs::write(sandbox.join("config/database.php"), "sandbox db").unwrap();
        fs::write(site.join("config/database.php"), "live db").unwrap();
        fs::write(sandbox.join(".htaccess"), "sandbox rules").unwrap();
        fs::write(site.join(".htaccess"), "live rules").unwrap();

        let mut config = Config::default();
        config.archive.dir = dir.path().join("archives");
        // `.htaccess` is a dotfile, and the walk hides those unless the
        // browser does -- see `diff::skip_hidden`. A protect list for a file
        // no plan ever contains would prove nothing, so this fixture is the
        // configuration in which the file is at risk.
        config.show_hidden = true;
        config.safety.protect = protect.iter().map(|p| (*p).to_owned()).collect();
        // SAFETY: the mutex above makes this the only thread touching these
        // for the lifetime of the harness.
        unsafe { std::env::set_var("LAZYSYNC_DEV_STATE_DIR", dir.path().join("state")) };
        unsafe { std::env::set_var("LAZYSYNC_DEV_CONFIG_DIR", dir.path().join("config")) };
        fs::create_dir_all(dir.path().join("config")).unwrap();

        let app = App::new(config, sandbox, site).unwrap();
        Self {
            app,
            dispatcher: Dispatcher::new(Duration::from_millis(500)),
            dir,
            _guard: guard,
        }
    }

    /// A `local` bookmark over the same pair, carrying its own patterns.
    fn bookmark(&self, protect: &[&str]) -> Bookmark {
        let mut bookmark = Bookmark::from_target("deploy", &Target::new(Protocol::Local, ""));
        bookmark.local_path = Some(self.dir.path().join("sandbox"));
        bookmark.remote_path = Some(self.dir.path().join("site"));
        bookmark.protect = Some(protect.iter().map(|p| (*p).to_owned()).collect());
        bookmark
    }

    fn open(&mut self, bookmark: &Bookmark) {
        self.app.begin_open(bookmark);
        assert_eq!(
            self.app.screen,
            Screen::Browser,
            "a local bookmark opens straight into the browser: {}",
            self.app.status
        );
    }

    fn press(&mut self, keys: &str) {
        for ch in keys.chars() {
            let key = ModifiedKey::plain(Key::Char(ch));
            let mode = self.app.mode();
            match self.dispatcher.key(mode, &self.app.keymaps, key) {
                Dispatch::Act(action) => self.app.handle(action),
                Dispatch::Text(ch) => self.app.handle_text(ch),
                Dispatch::Backspace => self.app.handle_backspace(),
                Dispatch::Pending | Dispatch::Unbound => {}
            }
        }
    }

    fn enter(&mut self) {
        let mode = self.app.mode();
        let key = ModifiedKey::plain(Key::Enter);
        if let Dispatch::Act(action) = self.dispatcher.key(mode, &self.app.keymaps, key) {
            self.app.handle(action);
        }
    }

    /// Leave the confirmation window without applying anything.
    fn esc(&mut self) {
        let mode = self.app.mode();
        let key = ModifiedKey::plain(Key::Esc);
        if let Dispatch::Act(action) = self.dispatcher.key(mode, &self.app.keymaps, key) {
            self.app.handle(action);
        }
    }

    /// Plan a mirror, which is the direction that both overwrites and
    /// deletes -- the one a protect list is for.
    fn mirror(&mut self) {
        self.press("sm");
        assert!(
            !self.app.planning_in_flight(),
            "a local walk should be finished by the time the key returns"
        );
        assert_eq!(
            self.app.screen,
            Screen::Confirm,
            "the plan should be waiting for confirmation: {}",
            self.app.status
        );
    }

    /// Put the cursor on the row for `path`, which is how every per-row key
    /// in this window chooses what it acts on.
    fn cursor_to(&mut self, path: &str) {
        let plan = self.app.plan.as_ref().expect("a plan");
        let entries = lazysync::ui::confirm::entries(plan, &self.app.folded);
        let wanted = PathBuf::from(path);
        let position = entries
            .iter()
            .position(|entry| {
                matches!(entry, lazysync::ui::confirm::Entry::Row { row, .. } if row.path == wanted)
            })
            .unwrap_or_else(|| panic!("{path} is not in the plan"));
        self.app.plan_cursor = position;
    }

    fn included(&self, path: &str) -> bool {
        self.row(path).included
    }

    fn row(&self, path: &str) -> &lazysync::sync::Row {
        let wanted = PathBuf::from(path);
        self.app
            .plan
            .as_ref()
            .expect("a plan")
            .rows
            .iter()
            .find(|row| row.path == wanted)
            .unwrap_or_else(|| panic!("{path} is not in the plan"))
    }

    /// What held a row, by the path it is for. `None` for a row nothing
    /// holds *and* for a path with no row at all -- which is why the tests
    /// that care about the difference use [`Harness::row`].
    fn protected_by(&self, path: &str) -> Option<String> {
        let wanted = PathBuf::from(path);
        let plan = self.app.plan.as_ref().expect("a plan");
        plan.rows
            .iter()
            .find(|row| row.path == wanted)
            .and_then(|row| row.protected.clone())
    }
}

/// The reason this is per connection and not only global: a document root's
/// `.htaccess` is the server's, and nothing in `config.toml` should have to
/// know which of your bookmarks is a document root.
#[test]
fn a_connections_patterns_are_added_to_the_configured_ones() {
    let mut h = Harness::new(&["**/config/database.php"]);
    let bookmark = h.bookmark(&[".htaccess"]);
    h.open(&bookmark);
    h.mirror();

    assert_eq!(
        h.protected_by("config/database.php").as_deref(),
        Some("**/config/database.php"),
        "the configured floor still holds with a bookmark open"
    );
    assert_eq!(
        h.protected_by(".htaccess").as_deref(),
        Some(".htaccess"),
        "and the connection's own pattern holds too -- added, not instead"
    );

    let plan = h.app.plan.as_ref().unwrap();
    assert_eq!(plan.protect_patterns, 2, "both lists are counted");
    assert_eq!(plan.protected, 2);
}

/// And it is a property of the connection, not of the session: the patterns
/// must not leak into the next one. The hazard is the direction that reads
/// safe -- a list from a connection you have closed, still quietly excluding
/// rows from a plan that has nothing to do with it.
///
/// A bookmark carrying no patterns is the other half of the same test, and
/// the state every existing connection is in.
#[test]
fn the_patterns_do_not_outlive_the_connection() {
    let mut h = Harness::new(&["**/config/database.php"]);
    let guarded = h.bookmark(&[".htaccess"]);
    h.open(&guarded);
    h.mirror();
    assert_eq!(h.protected_by(".htaccess").as_deref(), Some(".htaccess"));

    // Out of the confirmation window first: `c` there is a different key.
    h.esc();
    assert_eq!(h.app.screen, Screen::Browser, "{}", h.app.status);

    // `c` with two local panes closes without asking -- there is no session
    // to drop -- and leaves you in the connection list, which is the only way
    // back out of a connection.
    h.press("c");
    assert_eq!(h.app.screen, Screen::Bookmarks, "{}", h.app.status);

    let mut plain = h.bookmark(&[]);
    plain.name = "plain".into();
    plain.protect = None;
    h.open(&plain);
    h.mirror();

    assert_eq!(
        h.protected_by("config/database.php").as_deref(),
        Some("**/config/database.php"),
        "the configured floor is still the floor"
    );
    assert_eq!(
        h.protected_by(".htaccess"),
        None,
        "but the previous connection's pattern is gone"
    );

    let plan = h.app.plan.as_ref().unwrap();
    assert_eq!(plan.protect_patterns, 1);
    assert_eq!(plan.protected, 1);
}

// ── The per-row override ────────────────────────────────────────────────────

/// `P` asks before it does anything, and the question has to name both halves
/// of the decision: the file, and the pattern holding it. "May I write this
/// one file" and "may I stop protecting credentials" get different answers,
/// and a dialog that only names one of them is asking the wrong question.
#[test]
fn the_override_asks_naming_the_file_and_the_pattern() {
    let mut h = Harness::new(&["**/config/database.php"]);
    h.mirror();
    h.cursor_to("config/database.php");
    h.press("P");

    let Overlay::Question(question) = &h.app.overlay else {
        panic!("P must ask first: {}", h.app.status);
    };
    assert!(
        question.text.contains("config/database.php"),
        "{}",
        question.text
    );
    assert!(
        question.text.contains("**/config/database.php"),
        "the pattern is half the decision: {}",
        question.text
    );

    // And the dialog opens on "no", like every other one -- so an Enter that
    // was meant for the plan does not lift a protect rail.
    h.enter();
    assert!(matches!(h.app.overlay, Overlay::None), "{}", h.app.status);
    assert!(!h.row("config/database.php").overridden);
    assert!(!h.included("config/database.php"));
}

/// Answered yes, the row goes in and stays in. **The staying is the feature**:
/// `safety::check` re-runs after every inclusion change, and an override that
/// the next keystroke silently undid would be worse than none -- you would
/// believe the file was going and it would not be.
#[test]
fn an_override_survives_every_later_inclusion_change() {
    let mut h = Harness::new(&["**/config/database.php"]);
    h.mirror();
    h.cursor_to("config/database.php");
    h.press("Py");

    assert!(h.row("config/database.php").overridden, "{}", h.app.status);
    assert!(
        h.included("config/database.php"),
        "pressing P is a request to write the file, not just to unlock it"
    );
    assert_eq!(h.app.plan.as_ref().unwrap().overridden, 1);
    assert_eq!(
        h.protected_by("config/database.php").as_deref(),
        Some("**/config/database.php"),
        "the row keeps its mark: it is still a protected path, written anyway"
    );

    // Every key that re-runs the safety check, including the two that take no
    // argument and so cannot be told which row was meant.
    h.press("a");
    assert!(
        h.included("config/database.php"),
        "include-all: {}",
        h.app.status
    );
    h.press("i");
    h.press("i");
    assert!(
        h.included("config/database.php"),
        "invert twice: {}",
        h.app.status
    );

    // `only` on another row excludes this one, which is an ordinary
    // exclusion and allowed -- but it must not take the override with it, or
    // the next `a` would quietly leave the file behind.
    h.cursor_to(".htaccess");
    h.press("o");
    assert!(!h.included("config/database.php"));
    assert!(
        h.row("config/database.php").overridden,
        "only-this excluded the row; it must not have revoked the override"
    );
    h.press("a");
    assert!(h.included("config/database.php"));

    h.cursor_to("config/database.php");
    h.press("P");
    assert!(
        matches!(h.app.overlay, Overlay::None),
        "a second P puts the rail back without asking -- that direction is safe"
    );
    assert!(!h.row("config/database.php").overridden);
    assert!(
        !h.included("config/database.php"),
        "and the rail forces it out again"
    );
}

/// The row under the cursor has to be protected for `P` to mean anything, and
/// saying so is better than a key that appears not to work.
#[test]
fn the_override_says_so_when_there_is_nothing_to_override() {
    let mut h = Harness::new(&["**/config/database.php"]);
    h.mirror();
    h.cursor_to(".htaccess");
    h.press("P");

    assert!(matches!(h.app.overlay, Overlay::None));
    assert!(
        h.app.status.contains("not protected"),
        "a key that does nothing has to say why: {}",
        h.app.status
    );
}

/// The override is the one thing in a run somebody chose rather than
/// configured, so it is written down -- with the pattern, which is the part
/// that cannot be reconstructed from the file list afterwards.
#[test]
fn an_override_is_what_the_audit_entry_leads_with() {
    let mut h = Harness::new(&["**/config/database.php"]);
    h.mirror();
    h.cursor_to("config/database.php");
    h.press("Py");

    let overrides = h.app.plan.as_ref().unwrap().overrides();
    assert_eq!(
        overrides,
        vec!["config/database.php (**/config/database.php)".to_owned()]
    );
}
