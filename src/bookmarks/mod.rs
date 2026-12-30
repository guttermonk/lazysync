//! Saved connections.
//!
//! A bookmark stores **everything except the password**, which is the point of
//! difference from termscp: it keeps the local working directory and a sync
//! profile reference as well as the connection details, so opening a bookmark
//! restores both panes rather than just the remote one.
//!
//! The connection fields are declared here rather than flattened in from
//! [`Target`]. That is deliberate: `#[serde(flatten)]` is incompatible with
//! `deny_unknown_fields`, and this is a file people hand-edit to add a
//! `local_path`, so a silently ignored typo is worth avoiding more than the
//! duplication costs. [`Bookmark::target`] and [`Bookmark::set_target`] are
//! the only places the two representations meet, and a round-trip test pins
//! them together.

pub mod secrets;

use std::{
    fs,
    path::{Path, PathBuf},
};

use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};

use crate::{
    config::SyncMode,
    connection::{AuthMethod, Protocol, Target},
};

/// One saved connection.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Bookmark {
    /// What the bookmark list shows, and the only thing shown when opening it.
    pub name: String,

    // ── Connection, mirroring `Target` ───────────────────────────────────
    pub protocol: Protocol,
    pub host: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub port: Option<u16>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub username: Option<String>,
    #[serde(default)]
    pub auth: AuthMethod,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub identity_file: Option<PathBuf>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub remote_path: Option<PathBuf>,

    // ── The parts termscp does not keep ──────────────────────────────────
    /// Local working directory, opened in the left pane.
    ///
    /// Also what zide auto-open matches the invocation directory against.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub local_path: Option<PathBuf>,

    /// Name of a `[profiles.<name>]` entry in `config.toml`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sync_profile: Option<String>,

    /// Paths this connection must never write or remove, added to
    /// `[safety] protect` while it is open.
    ///
    /// **Additive, never a replacement.** The global list is a floor -- the
    /// things that are never safe anywhere -- and this is what is unsafe
    /// *here*. A connection that could narrow the floor would be a way to
    /// turn protection off by opening the right bookmark.
    ///
    /// It exists because the hazard is per hop rather than per file. A
    /// document root's `.htaccess` must never travel from a sandbox to the
    /// site it publishes to, and is ordinary deployable config on the hop
    /// from a sandbox to its own server -- same filename, same tree, two
    /// connections, opposite answers. A global list cannot say that, and
    /// saying it in the global list means refusing deploys somebody makes
    /// several times a day.
    ///
    /// `default` and `skip_serializing_if` for the reason every optional
    /// field here has them: `deny_unknown_fields` would turn an older
    /// `bookmarks.toml` into a parse error, which loses the whole list.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub protect: Option<Vec<String>>,

    /// Where archives of this connection's trees are kept, overriding
    /// `[archive] dir`.
    ///
    /// For the case the global setting cannot express: one tree worth keeping
    /// on a big disk that is backed up, and everything else in the default
    /// store. It applies while this bookmark is open and only then -- `sa`
    /// works on any local pane, including with no bookmark open at all, and a
    /// setting that silently did nothing in half the places the key works
    /// would be worse than not having it.
    ///
    /// **Splitting the store is why the archive list reads several.**
    /// `App::archive_stores` gathers the default and every directory any
    /// bookmark names, so an archive taken under this connection is still
    /// listed when it is not open. Without that, archives would disappear
    /// from the one screen that exists to find them.
    ///
    /// `default` and `skip_serializing_if` are not decoration: this struct is
    /// `deny_unknown_fields`, so a field without them turns every
    /// `bookmarks.toml` written before it existed into a parse error -- which
    /// loses the whole list, silently, with only the built-in entry left. See
    /// the round-trip test at the foot of this file.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub archive_dir: Option<PathBuf>,

    /// What Enter on a file syncs with.
    ///
    /// Enter on a *directory* enters it, as it always has. On a file it used
    /// to say "opening files is not implemented yet"; with this set it plans
    /// a sync of that one file instead, or of the marked ones if any are
    /// marked.
    ///
    /// `None` by default, and that matters: Enter is the key people press
    /// without deciding to, and a default that transferred files would make
    /// the most reflexive keystroke in the program the one that writes to a
    /// server. Opt in per connection, which is also why it lives here rather
    /// than in `config.toml` -- "Enter pushes" is a sane thing to want for a
    /// deploy target and an alarming one for a backup you pull from.
    ///
    /// Falls back to the mode of [`Self::sync_profile`] when that is set;
    /// see `App::default_sync_mode`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub default_sync: Option<SyncMode>,

    /// Turn synchronized browsing on when this bookmark opens.
    #[serde(default)]
    pub sync_browse: bool,

    /// Whether the password may be kept in the OS keyring.
    ///
    /// Opt-in, and false by default: storing a secret is a decision the user
    /// should make per host, not a side effect of saving a bookmark.
    #[serde(default)]
    pub remember_password: bool,

    /// Supplied by lazysync rather than by the user, and never written to
    /// disk.
    ///
    /// `skip` rather than `skip_serializing_if`: it must not round-trip at
    /// all. If it were ever read back from `bookmarks.toml`, deleting the
    /// built-in entry would become possible by hand-editing a flag, and the
    /// file would carry an entry that the next version might define
    /// differently.
    #[serde(skip)]
    pub builtin: bool,
}

impl Bookmark {
    /// The name of the built-in local entry.
    ///
    /// A constant because three places need to agree on it: the entry itself,
    /// the check that stops a user's bookmark colliding with it, and the
    /// refusal to delete it.
    pub const LOCAL_TRANSFER: &'static str = "Local transfer";

    /// The built-in entry for syncing two directories on this machine.
    ///
    /// Esc on the connection list used to drop straight into a two-pane
    /// browser. That browser was useful -- `~/photos` to a mounted backup
    /// drive is a real sync, and needs no server -- but arriving there was
    /// not: nothing had been chosen, nothing said what the screen was, and
    /// the right-hand pane was captioned `remote` while listing local files.
    ///
    /// Making it an entry in the list fixes the category error. It is a thing
    /// you *open*, like every other row, so it can be read before it is used,
    /// it inherits the whole screen's conventions, and the way back out is
    /// the way back out of any connection.
    ///
    /// It is not written to `bookmarks.toml` and cannot be deleted, because
    /// "my machine" is not a connection someone configured -- it is always
    /// there, and an empty connection list should still be able to do
    /// something.
    pub fn local_transfer() -> Self {
        Self {
            name: Self::LOCAL_TRANSFER.to_string(),
            protocol: Protocol::Local,
            host: String::new(),
            port: None,
            username: None,
            auth: AuthMethod::default(),
            identity_file: None,
            // Both sides start at home. Not the invocation directory: this
            // entry is reached from the connection list, where the directory
            // lazysync happened to be launched in is not what you are asking
            // for -- and a sync tool opening somewhere arbitrary on both
            // sides is how the wrong pair of trees gets compared.
            remote_path: None,
            local_path: None,
            sync_profile: None,
            protect: None,
            archive_dir: None,
            default_sync: None,
            sync_browse: false,
            remember_password: false,
            builtin: true,
        }
    }

    /// A new bookmark for `target`.
    pub fn from_target(name: impl Into<String>, target: &Target) -> Self {
        let mut bookmark = Self {
            name: name.into(),
            protocol: target.protocol,
            host: String::new(),
            port: None,
            username: None,
            auth: AuthMethod::default(),
            identity_file: None,
            remote_path: None,
            local_path: None,
            sync_profile: None,
            protect: None,
            archive_dir: None,
            default_sync: None,
            sync_browse: false,
            remember_password: false,
            builtin: false,
        };
        bookmark.set_target(target);
        bookmark
    }

    /// The connection this bookmark describes.
    pub fn target(&self) -> Target {
        Target {
            protocol: self.protocol,
            host: self.host.clone(),
            port: self.port,
            username: self.username.clone(),
            auth: self.auth,
            identity_file: self.identity_file.clone(),
            remote_path: self.remote_path.clone(),
        }
    }

    /// Replace the connection fields, leaving name, paths and profile alone.
    pub fn set_target(&mut self, target: &Target) {
        self.protocol = target.protocol;
        self.host = target.host.clone();
        self.port = target.port;
        self.username = target.username.clone();
        self.auth = target.auth;
        self.identity_file = target.identity_file.clone();
        self.remote_path = target.remote_path.clone();
    }

    /// The keyring entry this bookmark's password lives under.
    pub fn secret_key(&self) -> String {
        secrets::key_for(&self.name)
    }

    /// Whether opening this bookmark asks for a password *without* consulting
    /// the keyring first.
    ///
    /// For the bookmark list's one-line description, which draws on every
    /// frame and must not hit the credential store to do it. The real
    /// decision is in `App::collect_secret_and_open` and turns on whether a
    /// password was actually found: `remember_password` is a statement about
    /// where the password should be kept, not a promise that one is there.
    pub fn needs_password_prompt(&self) -> bool {
        self.auth.needs_secret_upfront() && !self.remember_password
    }
}

/// `bookmarks.toml`.
///
/// Separate from `config.toml` because lazysync writes to this one from the
/// UI, and round-tripping a hand-commented config through a serializer would
/// eat the comments.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields, default)]
pub struct BookmarkStore {
    /// Saved connections, in display order.
    #[serde(rename = "bookmark")]
    pub bookmarks: Vec<Bookmark>,

    /// Connections opened by URL rather than saved, newest first.
    ///
    /// Kept separate from bookmarks, as termscp does -- but unlike termscp
    /// these keep their local path too, so promoting a recent to a bookmark
    /// does not lose it.
    #[serde(rename = "recent")]
    pub recents: Vec<Bookmark>,
}

/// How many recent connections to keep.
///
/// Enough to cover "the thing I was doing yesterday" without the list
/// becoming something you have to scroll.
pub const MAX_RECENTS: usize = 10;

impl BookmarkStore {
    /// Load from `path`, or return an empty store if it does not exist.
    pub fn load(path: &Path) -> Result<Self> {
        let text = match fs::read_to_string(path) {
            Ok(text) => text,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                return Ok(Self::default());
            }
            Err(e) => return Err(e).with_context(|| format!("reading {}", path.display())),
        };

        toml::from_str(&text).with_context(|| format!("parsing {}", path.display()))
    }

    pub fn load_default() -> Result<Self> {
        Self::load(&path())
    }

    /// Write the store back.
    ///
    /// Via a temporary file and a rename, so an interrupted write cannot leave
    /// a truncated `bookmarks.toml` -- which would lose every saved
    /// connection at once.
    ///
    /// **A symlink is written *through*, not replaced.** `rename(2)` onto a
    /// symlink replaces the link itself, which is wrong wherever something
    /// else owns this file: a dotfiles repo symlink would be silently turned
    /// into a regular file, and a home-manager symlink into the Nix store
    /// would be clobbered -- with the breakage surfacing later, as a failed
    /// `home-manager switch` complaining about an unexpected file.
    ///
    /// Resolving the link first means the write lands where the user pointed
    /// it. Where that target cannot be written -- which is exactly the
    /// declaratively-managed case -- the failure is explained in those terms
    /// by [`explain_write_failure`], rather than as a bare `Read-only file
    /// system` naming a temporary file in the Nix store.
    ///
    /// The explanation comes from the failed write and not from a check
    /// beforehand, because the check that used to run here was wrong on the
    /// system it was written for: `/nix/store` has its write bits set and is
    /// read-only by *mount*, so inspecting permissions said "writable" and
    /// the tailored message never appeared.
    pub fn save(&self, path: &Path) -> Result<()> {
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent).with_context(|| format!("creating {}", parent.display()))?;
        }

        // `read_link` rather than `canonicalize`: the target may not exist
        // yet, and canonicalize fails in that case.
        let target = match fs::read_link(path) {
            Ok(dest) if dest.is_absolute() => dest,
            // A relative symlink resolves against the link's own directory.
            Ok(dest) => path.parent().unwrap_or(Path::new(".")).join(dest),
            // Not a symlink, or does not exist yet.
            Err(_) => path.to_path_buf(),
        };

        // Built-in entries are lazysync's, not the user's. Writing one out
        // would put an entry in their file that a later version might define
        // differently, and that they would then be unable to get rid of.
        let persisted = Self {
            bookmarks: self
                .bookmarks
                .iter()
                .filter(|b| !b.builtin)
                .cloned()
                .collect(),
            recents: self.recents.clone(),
        };
        let rendered = toml::to_string_pretty(&persisted).context("rendering bookmarks as TOML")?;

        // The temporary file goes beside the *target*, because a rename cannot
        // cross filesystems and the target may be somewhere else entirely.
        let temporary = target.with_extension("toml.tmp");

        // The explanation replaces the context rather than hiding under it:
        // `anyhow` shows only the outermost message, and "writing
        // /nix/store/….tmp" is precisely the line that says nothing useful.
        if let Err(e) = fs::write(&temporary, &rendered) {
            return Err(explain_write_failure(&e, path, &target).unwrap_or_else(|| {
                anyhow::Error::new(e).context(format!("writing {}", temporary.display()))
            }));
        }

        if let Err(e) = fs::rename(&temporary, &target) {
            return Err(explain_write_failure(&e, path, &target).unwrap_or_else(|| {
                anyhow::Error::new(e).context(format!("replacing {}", target.display()))
            }));
        }

        Ok(())
    }

    pub fn save_default(&self) -> Result<()> {
        self.save(&path())
    }

    pub fn get(&self, name: &str) -> Option<&Bookmark> {
        self.bookmarks.iter().find(|b| b.name == name)
    }

    pub fn get_mut(&mut self, name: &str) -> Option<&mut Bookmark> {
        self.bookmarks.iter_mut().find(|b| b.name == name)
    }

    /// Add a bookmark, or replace one of the same name.
    ///
    /// Replacing rather than appending: two bookmarks with one name would make
    /// `lazysync open <name>` ambiguous and the list confusing.
    pub fn upsert(&mut self, bookmark: Bookmark) {
        match self.bookmarks.iter_mut().find(|b| b.name == bookmark.name) {
            Some(existing) => *existing = bookmark,
            None => self.bookmarks.push(bookmark),
        }
    }

    /// Remove a bookmark, returning it.
    ///
    /// Built-in entries are not removable, and this is the single place that
    /// enforces it rather than a check at the one call site that exists
    /// today: a store that can be emptied of the local entry by any future
    /// caller is a store where the invariant is a convention.
    pub fn remove(&mut self, name: &str) -> Option<Bookmark> {
        let index = self
            .bookmarks
            .iter()
            .position(|b| b.name == name && !b.builtin)?;
        Some(self.bookmarks.remove(index))
    }

    /// Put the built-in entries in place.
    ///
    /// Last, not first. The cursor opens on row 0, and the entry you least
    /// often want should not be the one sitting under it every launch --
    /// nor should adding a built-in row push everybody's real connections
    /// down by one.
    ///
    /// Called after loading, so a `bookmarks.toml` that happens to contain a
    /// connection named "Local transfer" -- written by hand, or by an older
    /// version -- cannot shadow or duplicate this one.
    pub fn add_builtins(&mut self) {
        self.bookmarks
            .retain(|b| b.name != Bookmark::LOCAL_TRANSFER);
        self.bookmarks.push(Bookmark::local_transfer());
    }

    /// Record a connection that was opened without being saved.
    pub fn push_recent(&mut self, bookmark: Bookmark) {
        // Dedupe on where it points, not on the generated name: connecting to
        // the same host twice should move one entry to the top rather than
        // filling the list with near-duplicates.
        let target = bookmark.target();
        self.recents.retain(|r| r.target() != target);
        self.recents.insert(0, bookmark);
        self.recents.truncate(MAX_RECENTS);
    }

    /// A name not already in use, derived from `base`.
    pub fn unique_name(&self, base: &str) -> String {
        if self.get(base).is_none() {
            return base.to_owned();
        }
        (2..)
            .map(|n| format!("{base} ({n})"))
            .find(|candidate| self.get(candidate).is_none())
            // The range is unbounded, so some candidate always succeeds.
            .unwrap_or_else(|| base.to_owned())
    }
}

/// `$XDG_CONFIG_HOME/lazysync/bookmarks.toml`.
pub fn path() -> PathBuf {
    crate::config::config_dir().join("bookmarks.toml")
}

/// Say what a failed write means, where the meaning is worth more than the
/// error.
///
/// `None` for anything else, so an unexpected failure keeps its own words
/// rather than being explained away as something it is not.
///
/// **This replaced a check that looked at permission bits**, which did not
/// work where it was most needed. The declaratively-managed case is a config
/// file symlinked into the Nix store, and `/nix/store` is mode 1775 -- write
/// bits set for its owner and group, and read-only because it is *mounted*
/// `ro`. `Permissions::readonly` reports the bits, so it answered "writable",
/// the tailored message never appeared, and the save failed with a bare
/// `Read-only file system` naming a `.tmp` path in the store.
///
/// The bits were never going to be enough. They say nothing about a read-only
/// mount, nothing about a directory owned by somebody else, and nothing about
/// an ACL. The write itself answers all three, so the write is what gets
/// asked -- and `ErrorKind::ReadOnlyFilesystem` and `PermissionDenied` are
/// precise about which it was.
fn explain_write_failure(
    error: &std::io::Error,
    path: &Path,
    target: &Path,
) -> Option<anyhow::Error> {
    use std::io::ErrorKind;

    if !matches!(
        error.kind(),
        ErrorKind::ReadOnlyFilesystem | ErrorKind::PermissionDenied
    ) {
        return None;
    }

    // A symlink pointing somewhere unwritable is the declarative case:
    // home-manager and friends link the config file into the store.
    if target != path {
        return Some(anyhow::anyhow!(
            "{} is a symlink to {}, which cannot be written to ({error}) -- your bookmarks are \
             managed declaratively (home-manager, or similar), so add or edit them there rather \
             than here",
            path.display(),
            target.display()
        ));
    }

    Some(anyhow::anyhow!(
        "{} cannot be written to ({error}). If your configuration is managed declaratively, \
         change it there; otherwise check who owns the directory and whether it is mounted \
         read-only",
        path.display()
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    // ── Explaining a failed write ────────────────────────────────────────

    /// The case that got away. On NixOS the store is mode 1775 -- its write
    /// bits are *set* -- and read-only because it is mounted `ro`, so the
    /// permission check this replaced returned "writable" and the explanation
    /// never ran. The kernel is not vague about it: `EROFS`.
    #[test]
    fn a_read_only_mount_is_explained_even_though_the_bits_say_writable() {
        let link = Path::new("/home/greg/.config/lazysync/bookmarks.toml");
        let target = Path::new("/nix/store/abc-lazysync-bookmarks.toml");
        // EROFS, which is what a write into a read-only mount returns.
        let error = std::io::Error::from_raw_os_error(30);
        assert_eq!(error.kind(), std::io::ErrorKind::ReadOnlyFilesystem);

        let message = explain_write_failure(&error, link, target)
            .expect("a read-only filesystem is worth explaining")
            .to_string();

        assert!(
            message.contains("declaratively"),
            "it has to point at where the file is really managed: {message}"
        );
        assert!(
            message.contains("/nix/store/abc-lazysync-bookmarks.toml"),
            "and name the target, not just the link: {message}"
        );
    }

    /// Permission denied gets the same treatment -- a directory owned by
    /// somebody else is the other half of "cannot write here", and the bits
    /// did not catch that either.
    #[test]
    fn permission_denied_is_explained_too() {
        let path = Path::new("/etc/lazysync/bookmarks.toml");
        let error = std::io::Error::from(std::io::ErrorKind::PermissionDenied);

        let message = explain_write_failure(&error, path, path)
            .expect("permission denied is worth explaining")
            .to_string();

        assert!(
            message.contains("/etc/lazysync/bookmarks.toml"),
            "{message}"
        );
        assert!(
            !message.contains("symlink"),
            "nothing was a symlink here: {message}"
        );
    }

    /// Anything else keeps its own words. A disk that filled up is not a
    /// declaratively-managed config file, and saying so would send somebody
    /// to edit a Nix expression over a full partition.
    #[test]
    fn an_unrelated_failure_is_not_explained_away() {
        let path = Path::new("/home/greg/.config/lazysync/bookmarks.toml");
        for kind in [
            std::io::ErrorKind::StorageFull,
            std::io::ErrorKind::NotFound,
            std::io::ErrorKind::Interrupted,
        ] {
            let error = std::io::Error::from(kind);
            assert!(
                explain_write_failure(&error, path, path).is_none(),
                "{kind:?} should keep its own message"
            );
        }
    }

    fn sftp(name: &str, host: &str) -> Bookmark {
        let mut target = Target::new(Protocol::Sftp, host);
        target.username = Some("greg".into());
        target.remote_path = Some(PathBuf::from("/srv/www"));

        let mut bookmark = Bookmark::from_target(name, &target);
        bookmark.local_path = Some(PathBuf::from("/home/greg/proj"));
        bookmark
    }

    /// The headline difference from termscp, so it is asserted rather than
    /// assumed.
    #[test]
    fn a_bookmark_keeps_the_local_path() {
        let rendered = toml::to_string(&sftp("www", "box")).unwrap();
        assert!(rendered.contains("local_path"), "{rendered}");
        assert!(rendered.contains("/home/greg/proj"), "{rendered}");
    }

    /// And the thing it must never keep.
    #[test]
    fn a_bookmark_never_serializes_a_password() {
        let mut bookmark = sftp("www", "box");
        bookmark.auth = AuthMethod::Password;
        bookmark.remember_password = true;

        let rendered = toml::to_string(&bookmark).unwrap();

        // Matched per line rather than as a substring: `remember_password =
        // true` contains "password =", so a naive `contains` check here
        // passes for the wrong reason and would keep passing if a real
        // password field were ever added.
        let secret_field = rendered
            .lines()
            .map(str::trim)
            .find(|line| line.starts_with("password") || line.starts_with("secret"));
        assert_eq!(secret_field, None, "{rendered}");

        // The *flag* is stored; the secret is not.
        assert!(rendered.contains("remember_password = true"), "{rendered}");
    }

    #[test]
    fn target_round_trips_through_a_bookmark() {
        let mut target = Target::new(Protocol::Scp, "box.example.com");
        target.port = Some(2222);
        target.username = Some("deploy".into());
        target.auth = AuthMethod::Key;
        target.identity_file = Some(PathBuf::from("/home/greg/.ssh/id_ed25519"));
        target.remote_path = Some(PathBuf::from("/var/www"));

        let bookmark = Bookmark::from_target("prod", &target);
        assert_eq!(
            bookmark.target(),
            target,
            "set_target and target must stay in step, since the fields are declared twice"
        );
    }

    #[test]
    fn set_target_leaves_the_local_fields_alone() {
        let mut bookmark = sftp("www", "box");
        bookmark.sync_profile = Some("deploy".into());
        bookmark.sync_browse = true;

        let mut replacement = Target::new(Protocol::Sftp, "newbox");
        replacement.username = Some("root".into());
        bookmark.set_target(&replacement);

        assert_eq!(bookmark.host, "newbox");
        assert_eq!(bookmark.local_path, Some(PathBuf::from("/home/greg/proj")));
        assert_eq!(bookmark.sync_profile.as_deref(), Some("deploy"));
        assert!(bookmark.sync_browse);
    }

    #[test]
    fn a_store_round_trips_through_toml() {
        let mut store = BookmarkStore::default();
        store.upsert(sftp("www", "box"));
        store.upsert(sftp("backup", "nas"));

        let rendered = toml::to_string_pretty(&store).unwrap();
        let parsed: BookmarkStore = toml::from_str(&rendered).unwrap();

        assert_eq!(parsed, store);
        assert!(rendered.contains("[[bookmark]]"), "{rendered}");
    }

    /// The field added last, pinned twice over: it has to survive a round
    /// trip, and a file written before it existed has to keep loading.
    ///
    /// The second half is the one that bites. `Bookmark` is
    /// `deny_unknown_fields`, so a required field makes every older
    /// `bookmarks.toml` a parse error -- and a store that fails to parse
    /// takes the whole list with it, leaving only the built-in entry and no
    /// message naming the field.
    #[test]
    fn an_archive_directory_round_trips_and_is_optional() {
        let mut bookmark = sftp("www", "box");
        bookmark.archive_dir = Some(PathBuf::from("/mnt/keep/archives"));

        let mut store = BookmarkStore::default();
        store.upsert(bookmark);

        let rendered = toml::to_string_pretty(&store).unwrap();
        assert!(rendered.contains("archive_dir"), "{rendered}");
        assert_eq!(
            toml::from_str::<BookmarkStore>(&rendered).unwrap(),
            store,
            "what lazysync writes has to be what lazysync reads"
        );

        // A file from before the field existed.
        let older: BookmarkStore = toml::from_str(
            r#"
            [[bookmark]]
            name = "www"
            protocol = "sftp"
            host = "box"
            "#,
        )
        .expect("an older file must still load");
        assert_eq!(older.get("www").unwrap().archive_dir, None);

        // And nothing is written for the connections that do not set one, so
        // the file does not grow a line per bookmark for a feature most of
        // them are not using.
        let mut plain = BookmarkStore::default();
        plain.upsert(sftp("plain", "box"));
        assert!(
            !toml::to_string_pretty(&plain)
                .unwrap()
                .contains("archive_dir"),
            "an unset override must leave no trace"
        );
    }

    /// Same two pins for the protect list, plus the one that is particular to
    /// it: an empty list and no list have to render identically. `protect =
    /// []` read back as `Some(vec![])` would be a connection that looks like
    /// it guards something and guards nothing.
    #[test]
    fn a_connections_protect_list_round_trips_and_is_optional() {
        let mut bookmark = sftp("www", "box");
        bookmark.protect = Some(vec!["www/.htaccess".to_owned(), "robots.txt".to_owned()]);

        let mut store = BookmarkStore::default();
        store.upsert(bookmark);

        let rendered = toml::to_string_pretty(&store).unwrap();
        assert!(rendered.contains("robots.txt"), "{rendered}");
        assert_eq!(
            toml::from_str::<BookmarkStore>(&rendered).unwrap(),
            store,
            "what lazysync writes has to be what lazysync reads"
        );

        // A file from before the field existed.
        let older: BookmarkStore = toml::from_str(
            r#"
            [[bookmark]]
            name = "www"
            protocol = "sftp"
            host = "box"
            "#,
        )
        .expect("an older file must still load");
        assert_eq!(older.get("www").unwrap().protect, None);

        let mut plain = BookmarkStore::default();
        plain.upsert(sftp("plain", "box"));
        assert!(
            !toml::to_string_pretty(&plain).unwrap().contains("protect"),
            "an unset list must leave no trace"
        );
    }

    #[test]
    fn a_missing_file_is_an_empty_store_not_an_error() {
        let store = BookmarkStore::load(Path::new("/definitely/not/here.toml")).unwrap();
        assert!(store.bookmarks.is_empty());
    }

    #[test]
    fn a_malformed_file_names_itself() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("bookmarks.toml");
        fs::write(&path, "this is not toml {{{").unwrap();

        let err = BookmarkStore::load(&path).unwrap_err();
        assert!(err.to_string().contains("bookmarks.toml"), "{err}");
    }

    #[test]
    fn a_typo_in_a_bookmark_is_reported() {
        let err = toml::from_str::<BookmarkStore>(
            r#"
            [[bookmark]]
            name = "www"
            protocol = "sftp"
            host = "box"
            local_pth = "/home/greg/proj"
            "#,
        )
        .unwrap_err();
        assert!(err.to_string().contains("local_pth"), "{err}");
    }

    #[test]
    fn saving_and_loading_a_store_preserves_it() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("sub").join("bookmarks.toml");

        let mut store = BookmarkStore::default();
        store.upsert(sftp("www", "box"));
        store.save(&path).unwrap();

        assert_eq!(BookmarkStore::load(&path).unwrap(), store);
        assert!(
            !path.with_extension("toml.tmp").exists(),
            "the temporary file should have been renamed away"
        );
    }

    #[test]
    fn upsert_replaces_rather_than_duplicating_a_name() {
        let mut store = BookmarkStore::default();
        store.upsert(sftp("www", "box"));
        store.upsert(sftp("www", "newbox"));

        assert_eq!(store.bookmarks.len(), 1);
        assert_eq!(store.get("www").unwrap().host, "newbox");
    }

    #[test]
    fn remove_takes_the_bookmark_out() {
        let mut store = BookmarkStore::default();
        store.upsert(sftp("www", "box"));

        assert_eq!(store.remove("www").unwrap().host, "box");
        assert!(store.get("www").is_none());
        assert!(store.remove("www").is_none());
    }

    /// Reconnecting to the same host should move one entry up, not add a
    /// near-duplicate.
    #[test]
    fn recents_dedupe_on_the_connection_not_the_name() {
        let mut store = BookmarkStore::default();
        store.push_recent(sftp("one", "box"));
        store.push_recent(sftp("two", "nas"));
        store.push_recent(sftp("three", "box"));

        assert_eq!(store.recents.len(), 2);
        assert_eq!(store.recents[0].host, "box");
        assert_eq!(store.recents[1].host, "nas");
    }

    #[test]
    fn recents_are_capped() {
        let mut store = BookmarkStore::default();
        for i in 0..MAX_RECENTS + 5 {
            store.push_recent(sftp(&format!("n{i}"), &format!("host{i}")));
        }
        assert_eq!(store.recents.len(), MAX_RECENTS);
        // Newest first.
        assert_eq!(store.recents[0].host, format!("host{}", MAX_RECENTS + 4));
    }

    #[test]
    fn unique_name_avoids_collisions() {
        let mut store = BookmarkStore::default();
        assert_eq!(store.unique_name("box"), "box");

        store.upsert(sftp("box", "box"));
        assert_eq!(store.unique_name("box"), "box (2)");

        store.upsert(sftp("box (2)", "box"));
        assert_eq!(store.unique_name("box"), "box (3)");
    }

    /// The open screen shows only a name, which is only honest if agent and
    /// key auth really do skip the prompt.
    #[test]
    fn only_password_auth_prompts() {
        let mut bookmark = sftp("www", "box");

        bookmark.auth = AuthMethod::Agent;
        assert!(!bookmark.needs_password_prompt());

        bookmark.auth = AuthMethod::Key;
        assert!(!bookmark.needs_password_prompt());

        bookmark.auth = AuthMethod::Password;
        assert!(bookmark.needs_password_prompt());

        // ...unless it is in the keyring.
        bookmark.remember_password = true;
        assert!(!bookmark.needs_password_prompt());
    }
}
