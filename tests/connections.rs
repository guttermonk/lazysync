//! The bookmark list, the connection form, and zide auto-open.
//!
//! Driven through the real keymap, like `tests/browser.rs`: a key press goes
//! through `Dispatcher` and comes out as an action, so these cover the wiring
//! between keys, screens and the bookmark store. Nothing here touches the
//! network -- `tests/sftp.rs` does that against a real server.
//!
//! `LAZYSYNC_DEV_CONFIG_DIR` points the store at a temporary directory, so no
//! test can read or write the real `bookmarks.toml`.

use std::{fs, path::Path, sync::Mutex, time::Duration};

use lazysync::{
    app::{App, Overlay, Screen},
    bookmarks::{Bookmark, BookmarkStore},
    config::{Config, ZideMatch},
    connection::{AuthMethod, Protocol, Target},
    event::{Dispatch, Dispatcher},
    integrations::zide,
    keys::{Key, ModifiedKey},
};
use tempfile::TempDir;

/// `LAZYSYNC_DEV_CONFIG_DIR` is process-wide, so tests that set it take turns.
static CONFIG_DIR: Mutex<()> = Mutex::new(());

struct Harness {
    app: App,
    dispatcher: Dispatcher,
    _dir: TempDir,
    _guard: std::sync::MutexGuard<'static, ()>,
}

impl Harness {
    /// An app on the bookmark screen, with `bookmarks` already saved.
    fn new(bookmarks: &[Bookmark]) -> Self {
        Self::with_config(bookmarks, Config::default())
    }

    /// The same, for a test that needs a particular setting -- how the
    /// cursor is drawn, say, which decides what the list looks like.
    fn with_config(bookmarks: &[Bookmark], config: Config) -> Self {
        let guard = CONFIG_DIR.lock().unwrap_or_else(|e| e.into_inner());
        let dir = tempfile::tempdir().unwrap();

        // SAFETY: the mutex above makes this the only thread touching the
        // variable for the lifetime of the harness.
        unsafe { std::env::set_var("LAZYSYNC_DEV_CONFIG_DIR", dir.path()) };
        unsafe { std::env::set_var("LAZYSYNC_DEV_STATE_DIR", dir.path().join("state")) };

        let mut store = BookmarkStore::default();
        for bookmark in bookmarks {
            store.upsert(bookmark.clone());
        }
        store.save_default().unwrap();

        let here = dir.path().to_path_buf();
        let mut app = App::new(config, here.clone(), here).unwrap();
        app.start_on_bookmarks();

        Self {
            dispatcher: Dispatcher::new(Duration::from_millis(500)),
            app,
            _dir: dir,
            _guard: guard,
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

    fn enter(&mut self) {
        self.key(ModifiedKey::plain(Key::Enter));
    }

    fn tab(&mut self) {
        self.key(ModifiedKey::plain(Key::Tab));
    }

    fn right(&mut self) {
        self.key(ModifiedKey::plain(Key::Right));
    }

    fn esc(&mut self) {
        self.key(ModifiedKey::plain(Key::Esc));
    }

    /// Move the form cursor onto a labelled field and type into it.
    ///
    /// Matched against the label *as drawn*, which the protocol can change:
    /// a local pair's two paths are captioned `Left path` and `Right path`,
    /// because neither of them is remote.
    fn fill(&mut self, label: &str, text: &str) {
        let index = self.field_at(label);

        // Tab down from the top, so the movement goes through the keymap.
        //
        // Tab *until it arrives* rather than `index` times: a tab skips over
        // fields the chosen auth method makes irrelevant, so a press is no
        // longer the same thing as an index step.
        self.app.form.as_mut().unwrap().cursor = 0;
        let limit = self.app.form.as_ref().unwrap().fields.len() * 2;
        for _ in 0..limit {
            if self.app.form.as_ref().unwrap().cursor == index {
                break;
            }
            self.tab();
        }
        assert_eq!(
            self.app.form.as_ref().unwrap().cursor,
            index,
            "{label:?} could not be reached by tabbing -- is it dimmed for this auth method?"
        );
        self.press(text);
    }

    fn field_at(&self, label: &str) -> usize {
        let form = self.app.form.as_ref().expect("a form should be open");
        form.fields
            .iter()
            .position(|f| form.label(f.id) == label)
            .unwrap_or_else(|| panic!("no field labelled {label:?}"))
    }

    /// Cycle a choice field to a value, with the key that does it.
    fn choose(&mut self, label: &str, value: &str) {
        self.app
            .form
            .as_mut()
            .expect("a form should be open")
            .cursor = self.field_at(label);

        for _ in 0..16 {
            if self.app.form.as_ref().unwrap().focused().value.as_text() == value {
                return;
            }
            self.right();
        }
        panic!("{label:?} has no option named {value:?}");
    }

    /// What is on disk, which is what matters for a store that is written
    /// from the UI.
    fn saved(&self) -> BookmarkStore {
        BookmarkStore::load_default().unwrap()
    }
}

fn sftp(name: &str, host: &str) -> Bookmark {
    let mut target = Target::new(Protocol::Sftp, host);
    target.username = Some("greg".into());
    target.remote_path = Some("/srv/www".into());
    Bookmark::from_target(name, &target)
}

fn with_password(name: &str, host: &str) -> Bookmark {
    let mut bookmark = sftp(name, host);
    bookmark.auth = AuthMethod::Password;
    bookmark
}

#[test]
fn lazysync_can_open_on_the_bookmark_list() {
    let h = Harness::new(&[sftp("www", "box")]);
    assert_eq!(h.app.screen, Screen::Bookmarks);
    assert_eq!(
        h.app.visible_bookmarks().len(),
        2,
        "the saved connection, plus the built-in local entry"
    );
    assert_eq!(
        h.app.selected_bookmark().unwrap().name,
        "www",
        "the cursor opens on a real connection, not on the built-in"
    );
}

#[test]
fn the_list_navigates_with_vim_keys() {
    let mut h = Harness::new(&[sftp("a", "box"), sftp("b", "nas"), sftp("c", "vps")]);

    h.press("j");
    assert_eq!(h.app.selected_bookmark().unwrap().name, "b");
    h.press("gg");
    assert_eq!(h.app.selected_bookmark().unwrap().name, "a");

    // The built-in sits at the end, after the user's own connections.
    h.press("G");
    assert_eq!(
        h.app.selected_bookmark().unwrap().name,
        Bookmark::LOCAL_TRANSFER
    );
}

/// The built-in entry is lazysync's, not the user's: it is never written to
/// their file, and it cannot be deleted out of the list.
#[test]
fn the_local_entry_is_built_in_and_permanent() {
    let mut h = Harness::new(&[sftp("www", "box")]);

    h.press("G");
    let selected = h.app.selected_bookmark().unwrap();
    assert!(selected.builtin);
    assert_eq!(selected.name, Bookmark::LOCAL_TRANSFER);

    // `dd` does not even ask, because there is no answer that would work.
    h.press("dd");
    assert!(
        matches!(h.app.overlay, Overlay::None),
        "deleting it must not open a confirmation it cannot honour"
    );
    assert_eq!(
        h.app.selected_bookmark().unwrap().name,
        Bookmark::LOCAL_TRANSFER,
        "still there"
    );

    // And it never reaches bookmarks.toml.
    assert!(
        !h.saved()
            .bookmarks
            .iter()
            .any(|b| b.name == Bookmark::LOCAL_TRANSFER),
        "a built-in entry must not be written into the user's file"
    );
}

/// Opening it is how you get a two-local-pane browser -- the thing Esc used
/// to drop into without saying so.
#[test]
fn opening_the_local_entry_gives_two_local_panes() {
    let mut h = Harness::new(&[]);

    h.press("G");
    h.enter();

    assert_eq!(h.app.screen, Screen::Browser);
    for pane in &h.app.panes {
        assert_eq!(
            pane.vfs.scheme(),
            "local",
            "both sides of a local transfer are local"
        );
    }
    assert!(
        !h.app.sync_browse,
        "two panes that start in the same place must not be coupled, or the \
         second pane is a mirror you cannot steer"
    );
}

/// The built-in row always opens at `$HOME`, so a pair of directories you
/// sync regularly -- a sandbox against the site it publishes to -- has to be
/// saveable under a name like any other connection.
#[test]
fn a_local_connection_can_be_created_and_opened() {
    let trees = tempfile::tempdir().unwrap();
    let sandbox = trees.path().join("sandbox");
    let live = trees.path().join("www");
    fs::create_dir_all(&sandbox).unwrap();
    fs::create_dir_all(&live).unwrap();

    let mut h = Harness::new(&[]);

    h.press("n");
    h.choose("Protocol", "local");
    h.fill("Name", "publish");
    // Captioned for what they are once the protocol is local: two directories
    // on this machine, neither of them remote.
    h.fill("Left path", sandbox.to_str().unwrap());
    h.fill("Right path", live.to_str().unwrap());

    // There is no server, so the rows that say how to reach one are inert.
    let form = h.app.form.as_ref().unwrap();
    for label in ["Host", "Port", "Username", "Auth"] {
        let field = form.fields.iter().find(|f| f.label == label).unwrap();
        assert!(
            !form.is_relevant(field.id),
            "{label} has no meaning for a local pair"
        );
    }

    h.enter();
    assert_eq!(h.app.screen, Screen::Bookmarks, "{}", h.app.status);

    let saved = h.saved();
    let bookmark = saved.get("publish").expect("it should be on disk");
    assert_eq!(bookmark.protocol, Protocol::Local);
    assert_eq!(bookmark.host, "", "a local pair has no host to store");
    assert_eq!(bookmark.local_path.as_deref(), Some(sandbox.as_path()));
    assert_eq!(bookmark.remote_path.as_deref(), Some(live.as_path()));

    // And opening it needs no credential, no host key and no network.
    h.enter();
    assert_eq!(h.app.screen, Screen::Browser, "{}", h.app.status);
    for pane in &h.app.panes {
        assert_eq!(pane.vfs.scheme(), "local");
    }
    assert_eq!(h.app.panes[0].path(), sandbox.as_path());
    assert_eq!(h.app.panes[1].path(), live.as_path());
}

/// The built-in entry is put back under that name after every load, so a
/// saved one would vanish on the next launch rather than shadow it. The form
/// says so instead of reporting a save that does not survive.
#[test]
fn the_form_refuses_the_built_in_name() {
    let mut h = Harness::new(&[]);

    h.press("n");
    h.choose("Protocol", "local");
    h.fill("Name", Bookmark::LOCAL_TRANSFER);
    h.enter();

    assert_eq!(h.app.screen, Screen::Form, "it must not appear to save");
    assert!(
        h.app.status.contains(Bookmark::LOCAL_TRANSFER),
        "{}",
        h.app.status
    );
    assert!(h.saved().bookmarks.is_empty());
}

#[test]
fn n_opens_a_blank_form_and_esc_discards_it() {
    let mut h = Harness::new(&[]);

    h.press("n");
    assert_eq!(h.app.screen, Screen::Form);
    assert!(h.app.form.as_ref().unwrap().editing.is_none());

    h.esc();
    assert_eq!(h.app.screen, Screen::Bookmarks);
    assert!(h.app.form.is_none());
    assert!(h.saved().bookmarks.is_empty(), "discarding must not save");
}

/// The whole point of the form: connection details are entered there and
/// written to the store.
#[test]
fn a_new_connection_can_be_created_and_is_saved_to_disk() {
    let mut h = Harness::new(&[]);

    h.press("n");
    h.fill("Name", "www-prod");
    h.fill("Host", "box.example.com");
    h.fill("Port", "2222");
    h.fill("Username", "deploy");
    h.fill("Remote path", "/srv/www");
    h.fill("Local path", "/home/greg/proj");
    h.enter();

    assert_eq!(h.app.screen, Screen::Bookmarks);

    let saved = h.saved();
    let bookmark = saved.get("www-prod").expect("it should be on disk");
    assert_eq!(bookmark.host, "box.example.com");
    assert_eq!(bookmark.port, Some(2222));
    assert_eq!(bookmark.username.as_deref(), Some("deploy"));
    assert_eq!(bookmark.remote_path.as_deref(), Some(Path::new("/srv/www")));
    assert_eq!(
        bookmark.local_path.as_deref(),
        Some(Path::new("/home/greg/proj")),
        "the local path is the field termscp drops"
    );
}

#[test]
fn e_edits_the_selected_connection_and_saves_the_change() {
    let mut h = Harness::new(&[sftp("www", "box")]);

    h.press("e");
    assert_eq!(h.app.screen, Screen::Form);
    assert_eq!(h.app.form.as_ref().unwrap().editing.as_deref(), Some("www"));

    // Append to the host.
    h.fill("Host", ".example.com");
    h.enter();

    assert_eq!(h.saved().get("www").unwrap().host, "box.example.com");
    assert_eq!(h.saved().bookmarks.len(), 1, "editing must not duplicate");
}

/// A rename has to replace the entry, or the list grows a stale copy.
#[test]
fn renaming_a_connection_replaces_it_rather_than_duplicating() {
    let mut h = Harness::new(&[sftp("old", "box")]);

    h.press("e");
    // Clear the name, then type a new one.
    h.app.form.as_mut().unwrap().cursor = 0;
    for _ in 0..10 {
        h.key(ModifiedKey::plain(Key::Backspace));
    }
    h.press("new");
    h.enter();

    let saved = h.saved();
    assert_eq!(saved.bookmarks.len(), 1);
    assert!(saved.get("new").is_some());
    assert!(saved.get("old").is_none());
}

#[test]
fn the_form_refuses_to_save_without_a_name_or_host() {
    let mut h = Harness::new(&[]);

    h.press("n");
    h.enter();

    assert_eq!(h.app.screen, Screen::Form, "it should still be open");
    assert!(h.app.form.as_ref().unwrap().error.is_some());
    assert!(h.saved().bookmarks.is_empty());

    // Name alone is not enough either.
    h.fill("Name", "www");
    h.enter();
    assert_eq!(h.app.screen, Screen::Form);
    assert!(h
        .app
        .form
        .as_ref()
        .unwrap()
        .error
        .as_ref()
        .unwrap()
        .contains("host"));
}

/// Choice fields cycle with the arrow keys, because `h`/`l` and space have to
/// stay available for typing a path or a password.
#[test]
fn choice_fields_cycle_with_the_arrow_keys() {
    let mut h = Harness::new(&[]);

    h.press("n");
    h.fill("Name", "x");
    h.fill("Host", "box");

    // Move to Protocol and cycle it.
    h.app.form.as_mut().unwrap().cursor = 0;
    h.tab(); // Protocol
    h.right();

    h.enter();
    assert_eq!(h.saved().get("x").unwrap().protocol, Protocol::Scp);
}

/// Typing in a form must insert text rather than running browser commands.
#[test]
fn typed_characters_go_into_the_form_not_the_keymap() {
    let mut h = Harness::new(&[]);

    h.press("n");
    // `q` would quit in the browser and `S` would toggle sync browsing.
    h.fill("Name", "qS");

    assert!(!h.app.should_quit);
    assert_eq!(h.app.screen, Screen::Form);
    assert_eq!(
        h.app.form.as_ref().unwrap().fields[0].value,
        lazysync::ui::form::Value::Text("qS".into())
    );
}

#[test]
fn dd_asks_before_deleting_and_both_answers_act() {
    let mut h = Harness::new(&[sftp("www", "box"), sftp("nas", "nas")]);

    h.press("dd");
    assert!(
        matches!(h.app.overlay, Overlay::Question(_)),
        "deleting must ask: {:?}",
        h.app.overlay
    );

    // Decline.
    h.press("n");
    assert_eq!(h.saved().bookmarks.len(), 2, "no should not delete");

    // Accept.
    h.press("dd");
    h.press("y");
    let saved = h.saved();
    assert_eq!(saved.bookmarks.len(), 1);
    assert!(saved.get("www").is_none());
}

#[test]
fn slash_filters_the_list() {
    let mut h = Harness::new(&[sftp("www-prod", "box"), sftp("nas-backup", "nas")]);

    h.press("/");
    assert!(matches!(h.app.overlay, Overlay::Prompt(_)));
    h.press("nas");

    assert_eq!(h.app.visible_bookmarks().len(), 1);
    assert_eq!(h.app.selected_bookmark().unwrap().name, "nas-backup");

    h.enter(); // accept the filter
    assert_eq!(h.app.visible_bookmarks().len(), 1);

    // Esc with a filter set clears it rather than leaving the screen.
    h.esc();
    assert_eq!(
        h.app.visible_bookmarks().len(),
        3,
        "both connections, plus the built-in local entry"
    );
    assert_eq!(h.app.screen, Screen::Bookmarks);
}

/// The filter matches hosts too, which is the only place a host is matched
/// without being displayed.
#[test]
fn the_filter_also_matches_the_host() {
    let mut h = Harness::new(&[sftp("one", "box.example.com"), sftp("two", "nas.lan")]);

    h.press("/");
    h.press("example");
    assert_eq!(h.app.visible_bookmarks().len(), 1);
    assert_eq!(h.app.selected_bookmark().unwrap().name, "one");
}

/// Esc on the first screen has nothing to back out to.
///
/// It used to drop into the two-pane browser, which was the only way to
/// reach a local-to-local sync -- an undiscoverable route to a screen that
/// then mislabelled itself. That capability is now the "Local transfer" row
/// in this list, so Esc has no hidden job left to do.
#[test]
fn esc_on_an_unfiltered_list_stays_put() {
    let mut h = Harness::new(&[sftp("www", "box")]);

    h.esc();
    assert_eq!(
        h.app.screen,
        Screen::Bookmarks,
        "this is the first screen; there is nothing behind it"
    );
}

/// Esc out of the connection list has to be a door, not a trapdoor.
///
/// It dropped to the browser and nothing anywhere returned: no binding in
/// any mode set `Screen::Bookmarks` except the form and startup, so the only
/// way back to your connections was to quit and relaunch.
#[test]
fn the_browser_can_get_back_to_the_connection_list() {
    let mut h = Harness::new(&[sftp("www", "box")]);

    h.press("G"); // the built-in local entry
    h.enter();
    assert_eq!(h.app.screen, Screen::Browser);

    h.press("c");
    assert_eq!(
        h.app.screen,
        Screen::Bookmarks,
        "there must be a way back to the connections"
    );
    assert!(
        h.app
            .visible_bookmarks()
            .iter()
            .any(|(_, b)| b.name == "www"),
        "and the list still has the saved connections"
    );
}

/// A refusal has to look different from a label.
///
/// "Nothing happened" was the report for several messages that were on
/// screen at the time: they rendered in the ordinary foreground colour at
/// the end of a line of badges and counters that are also ordinary
/// foreground, so they read as furniture rather than as a reply.
#[test]
fn a_refusal_is_marked_as_one_and_does_not_linger() {
    use lazysync::app::StatusKind;

    let mut h = Harness::new(&[sftp("www", "box")]);

    h.press("G"); // the built-in entry, which cannot be deleted
    h.press("dd");
    assert_eq!(
        h.app.status_kind,
        StatusKind::Problem,
        "a refusal must not be styled like a label: {:?}",
        h.app.status
    );

    // The next action starts from ambient, so the colour cannot be inherited
    // by a message that is merely descriptive.
    h.press("gg");
    assert_eq!(
        h.app.status_kind,
        StatusKind::Note,
        "emphasis must not survive into the next action"
    );
}

/// With two local panes there is no session to end, so `c` must not invent
/// a question about one.
#[test]
fn leaving_a_local_browser_asks_nothing() {
    let mut h = Harness::new(&[]);

    h.press("G"); // the built-in local entry
    h.enter();
    assert_eq!(h.app.screen, Screen::Browser);

    h.press("c");
    assert!(
        matches!(h.app.overlay, Overlay::None),
        "nothing is connected, so there is nothing to confirm closing"
    );
    assert_eq!(h.app.screen, Screen::Bookmarks);
}

#[test]
fn an_empty_store_says_what_to_do() {
    let mut h = Harness::new(&[]);

    h.enter();
    assert!(
        h.app.status.contains('n'),
        "opening nothing should point at the key that adds one: {:?}",
        h.app.status
    );
}

/// Opening a password-auth bookmark must not prompt before the host key is
/// settled -- here the host does not resolve, so it fails at the check and
/// never asks.
#[test]
fn a_password_is_not_requested_before_the_host_is_verified() {
    let mut h = Harness::new(&[with_password("nas", "nonexistent.invalid")]);

    h.enter();

    assert!(
        !matches!(h.app.overlay, Overlay::Prompt(_)),
        "it must not ask for a password for a server it cannot verify: {:?}",
        h.app.overlay
    );
    assert!(h.app.status.contains("could not reach"), "{}", h.app.status);
}

/// A protocol that cannot connect yet must be refused by name.
#[test]
fn an_unimplemented_protocol_is_refused_with_the_reason() {
    let mut bookmark = sftp("bucket", "my-bucket");
    bookmark.protocol = Protocol::S3;

    let mut h = Harness::new(&[bookmark]);
    h.enter();

    assert!(h.app.status.contains("s3"), "{}", h.app.status);
    // The obstacle, not a phase number. A phase number is a promise, and
    // these have already slipped two of them -- "arrives in phase 6" was
    // still on screen the day phase 6 shipped without it.
    assert!(
        h.app.status.contains("bucket"),
        "the refusal should say what is missing: {}",
        h.app.status
    );
}

// ── zide auto-open ──────────────────────────────────────────────────────────

/// The popup case: lazysync is opened inside a bookmark's local path.
#[test]
fn the_working_directory_selects_a_bookmark() {
    let mut store = BookmarkStore::default();
    let mut bookmark = sftp("proj", "box");
    bookmark.local_path = Some("/home/greg/proj".into());
    store.upsert(bookmark);

    let (found, matched) =
        zide::single(&store, Path::new("/home/greg/proj"), ZideMatch::Ancestor).unwrap();

    assert_eq!(found.name, "proj");
    assert!(matched.is_exact());
}

/// And the reason ancestor matching exists: opening the popup from a
/// subdirectory should find the bookmark *and* say where to land.
#[test]
fn a_subdirectory_selects_the_bookmark_and_reports_the_subpath() {
    let mut store = BookmarkStore::default();
    let mut bookmark = sftp("proj", "box");
    bookmark.local_path = Some("/home/greg/proj".into());
    store.upsert(bookmark);

    let (found, matched) = zide::single(
        &store,
        Path::new("/home/greg/proj/src/api"),
        ZideMatch::Ancestor,
    )
    .unwrap();

    assert_eq!(found.name, "proj");
    assert_eq!(matched.relative, Path::new("src/api"));
    assert!(!matched.is_exact());
}

#[test]
fn auto_open_can_be_turned_off() {
    let mut store = BookmarkStore::default();
    let mut bookmark = sftp("proj", "box");
    bookmark.local_path = Some("/home/greg/proj".into());
    store.upsert(bookmark);

    assert!(zide::single(&store, Path::new("/home/greg/proj"), ZideMatch::Off).is_none());
}

/// A bookmarks file written by hand must load, since that is how someone adds
/// a `local_path` to an existing set.
#[test]
fn a_hand_written_bookmarks_file_loads() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("bookmarks.toml");
    fs::write(
        &path,
        r#"
        [[bookmark]]
        name = "www-prod"
        protocol = "sftp"
        host = "box.example.com"
        username = "greg"
        auth = "agent"
        remote_path = "/srv/www"
        local_path = "/home/greg/proj"
        sync_browse = true
        "#,
    )
    .unwrap();

    let store = BookmarkStore::load(&path).unwrap();
    let bookmark = store.get("www-prod").unwrap();

    assert_eq!(bookmark.host, "box.example.com");
    assert_eq!(
        bookmark.local_path.as_deref(),
        Some(Path::new("/home/greg/proj"))
    );
    assert!(bookmark.sync_browse);
    assert!(
        !bookmark.needs_password_prompt(),
        "agent auth should open without asking for anything"
    );
}

// ── Declarative management ──────────────────────────────────────────────────

/// A symlinked `bookmarks.toml` is written *through*, not replaced.
///
/// `rename(2)` onto a symlink replaces the link itself. That silently turns a
/// dotfiles symlink into a regular file, and clobbers a home-manager symlink
/// into the Nix store -- where the breakage shows up later as a failed
/// `home-manager switch` complaining about an unexpected file.
#[test]
fn a_symlinked_store_is_written_through_rather_than_replaced() {
    let dir = tempfile::tempdir().unwrap();
    let real = dir.path().join("dotfiles/bookmarks.toml");
    std::fs::create_dir_all(real.parent().unwrap()).unwrap();
    std::fs::write(&real, "").unwrap();

    let link = dir.path().join("config/bookmarks.toml");
    std::fs::create_dir_all(link.parent().unwrap()).unwrap();
    std::os::unix::fs::symlink(&real, &link).unwrap();

    let mut store = BookmarkStore::default();
    store.upsert(sftp("box", "example.com"));
    store.save(&link).expect("saving through the symlink");

    assert!(
        std::fs::symlink_metadata(&link)
            .unwrap()
            .file_type()
            .is_symlink(),
        "the symlink must survive the write"
    );
    assert!(
        std::fs::read_to_string(&real).unwrap().contains("box"),
        "and the content must have landed at the target"
    );

    // No debris beside the link.
    assert!(
        !link.with_extension("toml.tmp").exists(),
        "the temporary file belongs beside the target, not the link"
    );
}

/// And a symlink into somewhere unwritable is refused with an explanation,
/// rather than appearing to work.
///
/// This is the declaratively-managed case: home-manager points the file at
/// the Nix store, which is read-only.
#[test]
fn a_store_symlinked_somewhere_unwritable_says_why() {
    let dir = tempfile::tempdir().unwrap();

    let readonly = dir.path().join("store");
    std::fs::create_dir_all(&readonly).unwrap();
    let real = readonly.join("bookmarks.toml");
    std::fs::write(&real, "").unwrap();

    // Make the *directory* read-only, which is what blocks the rename.
    let mut permissions = std::fs::metadata(&readonly).unwrap().permissions();
    permissions.set_readonly(true);
    std::fs::set_permissions(&readonly, permissions).unwrap();

    let link = dir.path().join("config/bookmarks.toml");
    std::fs::create_dir_all(link.parent().unwrap()).unwrap();
    std::os::unix::fs::symlink(&real, &link).unwrap();

    let mut store = BookmarkStore::default();
    store.upsert(sftp("box", "example.com"));

    let error = store
        .save(&link)
        .expect_err("a read-only target cannot be written");
    let message = error.to_string();
    assert!(
        message.contains("declaratively"),
        "the message has to point at where the file is really managed: {message}"
    );

    // Restore permissions so the tempdir can be cleaned up.
    let mut permissions = std::fs::metadata(&readonly).unwrap().permissions();
    #[allow(clippy::permissions_set_readonly_false)]
    permissions.set_readonly(false);
    std::fs::set_permissions(&readonly, permissions).unwrap();
}

/// What the home-manager module generates has to be what lazysync parses.
///
/// This is the literal output of `module.nix` for a one-bookmark
/// configuration, pasted in. The module builds `[[bookmark]]` from its
/// `bookmarks` list, and the store deserializes `#[serde(rename = "bookmark")]`
/// -- two separate places that have to agree on a name, in two different
/// languages, with nothing but this test connecting them.
///
/// `deny_unknown_fields` is what makes it worth pinning: a field the module
/// spells differently is a hard parse error at startup, not a quiet default.
#[test]
fn the_home_manager_modules_output_is_what_the_store_expects() {
    let generated = r#"
[[bookmark]]
auth = "key"
host = "box.example.com"
local_path = "/home/tester/proj"
name = "www-prod"
protect = ["www/.htaccess"]
protocol = "sftp"
remote_path = "/srv/www"
sync_profile = "deploy"
username = "deploy"
"#;

    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("bookmarks.toml");
    std::fs::write(&path, generated).unwrap();

    let store = BookmarkStore::load(&path).expect("the module's own output must parse");
    assert_eq!(store.bookmarks.len(), 1);

    let bookmark = store.get("www-prod").expect("by name");
    assert_eq!(bookmark.protocol, Protocol::Sftp);
    assert_eq!(bookmark.auth, AuthMethod::Key);
    assert_eq!(bookmark.username.as_deref(), Some("deploy"));
    assert_eq!(
        bookmark.local_path.as_deref(),
        Some(Path::new("/home/tester/proj")),
        "the local path is the field this project exists partly to keep"
    );
    assert_eq!(bookmark.sync_profile.as_deref(), Some("deploy"));
    assert_eq!(
        bookmark.protect.as_deref(),
        Some(["www/.htaccess".to_owned()].as_slice()),
        "a declarative connection may carry its own rails"
    );

    // And nothing resembling a secret, which the module must never write into
    // the world-readable Nix store.
    assert!(
        !generated.contains("password"),
        "a declarative bookmark must not carry a password"
    );
    assert!(!bookmark.remember_password);
}

// ── How the list is drawn ────────────────────────────────────────────────

/// The screen as text, plus which cells are bold.
///
/// Both halves matter here: the widths are about what the text says, and the
/// emphasis is about which row you are on.
fn render(h: &mut Harness, width: u16) -> Vec<(String, String)> {
    use ratatui::{backend::TestBackend, style::Modifier, Terminal};

    let mut terminal = Terminal::new(TestBackend::new(width, 10)).unwrap();
    let app = &mut h.app;
    terminal
        .draw(|frame| lazysync::ui::draw(frame, app))
        .unwrap();

    let buffer = terminal.backend().buffer();
    (0..buffer.area.height)
        .map(|y| {
            let text: String = (0..buffer.area.width)
                .map(|x| buffer[(x, y)].symbol())
                .collect();
            let bold: String = (0..buffer.area.width)
                .map(|x| {
                    if buffer[(x, y)].modifier.contains(Modifier::BOLD) {
                        'B'
                    } else {
                        ' '
                    }
                })
                .collect();
            (text, bold)
        })
        .collect()
}

fn with_paths(name: &str, local: &str) -> Bookmark {
    let mut bookmark = Bookmark::from_target(name, &Target::new(Protocol::Sftp, "example.com"));
    bookmark.local_path = Some(local.into());
    bookmark
}

/// The columns were `Min(12)` for the name beside two `Percentage(40)` paths,
/// so the percentages took their share first and the name got exactly twelve
/// columns -- "Delta Gear S" -- with a third of the row left blank.
#[test]
fn a_name_is_not_truncated_while_the_row_sits_half_empty() {
    let mut h = Harness::new(&[
        with_paths("Delta Gear Sandbox SFTPS", "/srv/www/sandbox"),
        with_paths("nas", "/srv/backup"),
    ]);

    let screen = render(&mut h, 100);
    let text = screen
        .iter()
        .map(|(line, _)| line.as_str())
        .collect::<Vec<_>>()
        .join("\n");

    assert!(
        text.contains("Delta Gear Sandbox SFTPS"),
        "the whole name, not twelve columns of it:\n{text}"
    );
    assert!(
        text.contains("/srv/www/sandbox"),
        "and the path it belongs to:\n{text}"
    );
}

/// Headings, so the two paths are identifiable as local and remote without
/// opening the connection to find out.
#[test]
fn the_columns_say_what_they_are() {
    let mut h = Harness::new(&[with_paths("nas", "/srv/backup")]);

    let screen = render(&mut h, 100);
    // Not just "connection": the window's own border says that too.
    let heading = screen
        .iter()
        .map(|(line, _)| line.as_str())
        .find(|line| line.contains("local") && line.contains("remote"))
        .expect("a heading row");

    for column in ["connection", "via", "local", "remote"] {
        assert!(
            heading.contains(column),
            "{column:?} missing from {heading:?}"
        );
    }
}

/// The reported one: every name was bold, so with `cursor = "bold"` the row
/// under the cursor looked like all the others. The cursor keeps the
/// emphasis, and the rest of the list keeps the weight.
#[test]
fn only_the_selected_name_is_bold() {
    let mut config = Config::default();
    config.theme.cursor = lazysync::config::theme::CursorMark::Bold;

    let mut h = Harness::with_config(
        &[
            with_paths("first-connection", "/srv/one"),
            with_paths("second-connection", "/srv/two"),
        ],
        config,
    );

    let bold_at = |screen: &[(String, String)], needle: &str| {
        screen
            .iter()
            .find(|(line, _)| line.contains(needle))
            .map(|(line, bold)| {
                let at = line.find(needle).unwrap();
                bold[at..at + needle.len()].contains('B')
            })
            .unwrap_or_else(|| panic!("{needle:?} is not on screen"))
    };

    let screen = render(&mut h, 100);
    assert!(
        bold_at(&screen, "first-connection"),
        "the cursor starts on the first row, which is the bold one"
    );
    assert!(
        !bold_at(&screen, "second-connection"),
        "and no other name is bold"
    );

    // And it follows the cursor rather than being fixed to the first row.
    h.press("j");
    let screen = render(&mut h, 100);
    assert!(!bold_at(&screen, "first-connection"));
    assert!(bold_at(&screen, "second-connection"));
}

/// The bold comes from the cursor, not from the row -- so with the default
/// `cursor = "fill"`, which repaints instead of emboldening, no name is bold
/// at all. This is what made the first attempt at the rule unfixable from
/// here: the highlight style is patched over the cells, so a row cannot
/// opt out of what the cursor adds.
#[test]
fn with_a_filled_cursor_no_name_is_bold() {
    let mut h = Harness::new(&[
        with_paths("first-connection", "/srv/one"),
        with_paths("second-connection", "/srv/two"),
    ]);

    let screen = render(&mut h, 100);
    for name in ["first-connection", "second-connection"] {
        let (line, bold) = screen
            .iter()
            .find(|(line, _)| line.contains(name))
            .unwrap_or_else(|| panic!("{name:?} is not on screen"));
        let at = line.find(name).unwrap();
        assert!(
            !bold[at..at + name.len()].contains('B'),
            "{name:?} should not be bold under a filled cursor"
        );
    }
}

// ── Insecure protocols ──────────────────────────────────────────────────────

fn ftp(name: &str, host: &str) -> Bookmark {
    let mut target = Target::new(Protocol::Ftp, host);
    target.username = Some("greg".into());
    Bookmark::from_target(name, &target)
}

fn allowing_insecure(allow: bool) -> Config {
    let mut config = Config::default();
    config.connection.allow_insecure = allow;
    config
}

/// The default refuses plain FTP, which sends the password and every byte of
/// every file in the clear.
#[test]
fn plain_ftp_is_refused_by_default() {
    let mut h = Harness::with_config(&[ftp("legacy", "box")], Config::default());

    h.app.bookmark_cursor = h
        .app
        .visible_bookmarks()
        .iter()
        .position(|(_, b)| b.name == "legacy")
        .expect("the bookmark is listed");
    h.press("l");

    assert_eq!(
        h.app.screen,
        Screen::Bookmarks,
        "it must not have opened: {}",
        h.app.status
    );
    assert!(h.app.status.contains("clear"), "{}", h.app.status);
    assert!(
        h.app.status.contains("allow_insecure"),
        "the refusal has to name the way to say yes: {}",
        h.app.status
    );
    assert!(
        h.app.status.contains("ftps"),
        "and the secure alternative: {}",
        h.app.status
    );
}

/// **A bookmark that already names it is refused too.** A setting that only
/// filtered the protocol field would be decoration: bookmarks arrive from
/// hand-written files, from imports, and from versions that predate the
/// setting.
#[test]
fn an_existing_ftp_bookmark_is_refused_rather_than_only_hidden() {
    let mut h = Harness::with_config(&[ftp("legacy", "box")], Config::default());

    // Straight to the open path, as `lazysync open legacy` and the zide
    // auto-open both do.
    let bookmark = h.app.store.get("legacy").cloned().expect("the bookmark");
    h.app.begin_open(&bookmark);

    assert!(h.app.status.contains("clear"), "{}", h.app.status);
    assert!(!h.app.panes[1].vfs.has_session(), "nothing was opened");
}

/// And it is allowed when the setting says so: legacy servers that speak
/// nothing else are real.
#[test]
fn allow_insecure_permits_plain_ftp() {
    let mut h = Harness::with_config(&[ftp("legacy", "box")], allowing_insecure(true));

    let bookmark = h.app.store.get("legacy").cloned().expect("the bookmark");
    h.app.begin_open(&bookmark);

    // It gets as far as asking for a password, which is as far as a test with
    // no server can go. What matters is that it was not refused outright.
    assert!(!h.app.status.contains("in the clear"), "{}", h.app.status);
}

/// The protocol field does not offer what the setting forbids.
#[test]
fn the_form_does_not_offer_an_insecure_protocol() {
    let mut h = Harness::new(&[]);

    h.press("n");
    let form = h.app.form.as_ref().expect("the add form");
    let options = form
        .fields
        .iter()
        .find(|f| f.label == "Protocol")
        .map(|f| f.value.clone())
        .expect("a protocol field");

    let lazysync::ui::form::Value::Choice { options, .. } = options else {
        panic!("the protocol field is a choice");
    };
    assert!(options.iter().any(|o| o == "ftps"), "{options:?}");
    assert!(
        !options.iter().any(|o| o == "ftp"),
        "plain ftp must not be offered: {options:?}"
    );
}

/// But editing a bookmark that already uses it still shows it, rather than
/// silently rewriting the protocol to whatever happened to be first.
#[test]
fn editing_an_ftp_bookmark_still_shows_its_protocol() {
    let mut h = Harness::with_config(&[ftp("legacy", "box")], Config::default());

    h.app.bookmark_cursor = h
        .app
        .visible_bookmarks()
        .iter()
        .position(|(_, b)| b.name == "legacy")
        .expect("the bookmark is listed");
    h.press("e");

    let form = h.app.form.as_ref().expect("the edit form");
    let field = form
        .fields
        .iter()
        .find(|f| f.label == "Protocol")
        .expect("a protocol field");

    assert_eq!(
        match &field.value {
            lazysync::ui::form::Value::Choice { options, selected } => options[*selected].as_str(),
            other => panic!("the protocol field is a choice, got {other:?}"),
        },
        "ftp",
        "the field has to show what the bookmark says, or saving would change it"
    );
}
