//! Configuration: the whole of `config.toml`, with defaults.
//!
//! Every section in `config.example.toml` is represented here even where the
//! phase that uses it has not landed, so that a config file written against
//! the documented schema loads cleanly today and the value is simply unused.
//!
//! Unknown fields are an error rather than a warning. A silently ignored
//! `max_delete_fraciton` is a safety rail that looks configured and is not,
//! and the same goes for a misspelled action name. The cost is that a config
//! written for a newer lazysync fails on an older one, which for a local tool
//! is the cheaper mistake.

pub mod theme;

use std::{
    collections::BTreeMap,
    fs,
    path::{Path, PathBuf},
    time::Duration,
};

use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};

use crate::keys::{KeymapSection, Keymaps, Scope};

pub use theme::{Palette, Preset, Theme};

/// The parsed config file, before keymaps are resolved.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields, default)]
pub struct Config {
    /// Which pane has focus at startup.
    pub default_pane: PaneSide,
    /// Show dotfiles.
    pub show_hidden: bool,
    /// Sort key, optionally prefixed with `-` to reverse.
    pub sort: SortSpec,
    /// Directories before files, regardless of sort key.
    pub dirs_first: bool,
    /// Compute recursive directory sizes. Off by default because it costs one
    /// listing per subdirectory, which over SFTP is slow enough to feel.
    pub dir_sizes: bool,
    /// How long a chord waits before falling back to its shorter binding,
    /// in milliseconds.
    ///
    /// Only consulted where there *is* a shorter binding -- `d` bound
    /// alongside `dd`. A chord with nothing to fall back on waits as long as
    /// you do; see `event::Dispatcher::poll_timeout`.
    pub chord_timeout_ms: u64,

    /// Report mouse clicks and the wheel to lazysync.
    ///
    /// On by default, and worth knowing what it costs: while lazysync is
    /// running, the terminal hands it the mouse, so dragging to select text
    /// selects nothing. Most terminals keep their own selection on
    /// shift+drag; turning this off gets it back unconditionally.
    pub mouse: bool,

    pub sync_browse: SyncBrowse,
    pub connection: Connection,
    pub editor: Editor,
    pub zide: Zide,
    pub compare: Compare,
    pub transfer: Transfer,
    pub safety: Safety,
    pub archive: Archive,
    pub confirm: Confirm,
    pub theme: Theme,

    /// Keymaps, per mode or shared.
    ///
    /// `[keys.browser]` is one mode's; `[keys.all]` is every mode that is not
    /// a text field, applied before each mode's own tables. Resolved into
    /// [`Keymaps`] by [`Config::keymaps`].
    pub keys: BTreeMap<Scope, KeymapSection>,

    /// Named sync profiles, referenced by bookmarks and `lazysync sync`.
    pub profiles: BTreeMap<String, Profile>,
}

impl Default for Config {
    fn default() -> Self {
        Self {
            default_pane: PaneSide::Local,
            show_hidden: false,
            sort: SortSpec::default(),
            dirs_first: true,
            dir_sizes: false,
            chord_timeout_ms: 500,
            mouse: true,
            sync_browse: SyncBrowse::default(),
            connection: Connection::default(),
            editor: Editor::default(),
            zide: Zide::default(),
            compare: Compare::default(),
            transfer: Transfer::default(),
            safety: Safety::default(),
            archive: Archive::default(),
            confirm: Confirm::default(),
            theme: Theme::default(),
            keys: BTreeMap::new(),
            profiles: BTreeMap::new(),
        }
    }
}

impl Config {
    /// Load from `path`, or return the defaults if it does not exist.
    ///
    /// A missing file is not an error -- lazysync is usable with no config at
    /// all -- but a malformed one is, naming the file and the line.
    pub fn load(path: &Path) -> Result<Self> {
        let text = match fs::read_to_string(path) {
            Ok(text) => text,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                tracing::debug!("no config at {}, using defaults", path.display());
                return Ok(Self::default());
            }
            Err(e) => {
                return Err(e).with_context(|| format!("reading {}", path.display()));
            }
        };

        let config: Self =
            toml::from_str(&text).with_context(|| format!("parsing {}", path.display()))?;
        config
            .validate()
            .with_context(|| path.display().to_string())?;
        Ok(config)
    }

    /// What the parser cannot say on its own.
    ///
    /// Only one rule so far, and it is here rather than silently ignored
    /// because a keymap table that does nothing is indistinguishable from a
    /// broken feature -- the same reasoning that makes an unknown field an
    /// error rather than a warning.
    fn validate(&self) -> Result<()> {
        // Fail closed. A pattern that does not parse would otherwise protect
        // nothing, and a protect list that silently does nothing is exactly
        // the shape of a safety rail that is not there -- indistinguishable,
        // from the outside, from a clean run.
        if let Err(e) = crate::sync::filters::Filters::parse(&self.safety.protect) {
            anyhow::bail!("[safety] protect: {e}");
        }

        if self
            .keys
            .get(&Scope::All)
            .is_some_and(|shared| shared.base.is_some())
        {
            anyhow::bail!(
                "[keys.all] cannot have a `base` table: `base` means \"start from nothing but \
                 this\", and applying that to every mode would leave each one with no keys for \
                 its own actions -- no apply in the confirmation window, no delete in the \
                 connection list. Use `set`, `extra` or `unbind` here, or put `base` under the \
                 one mode it is meant for."
            );
        }
        Ok(())
    }

    /// Load from the default location, or an explicit override.
    pub fn load_default(override_path: Option<&Path>) -> Result<Self> {
        match override_path {
            Some(path) => Self::load(path),
            None => Self::load(&config_path()),
        }
    }

    /// The keymaps this config resolves to.
    pub fn keymaps(&self) -> Keymaps {
        Keymaps::resolve(&self.keys)
    }

    pub fn chord_timeout(&self) -> std::time::Duration {
        std::time::Duration::from_millis(self.chord_timeout_ms)
    }
}

/// Which of the two panes.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PaneSide {
    Local,
    Remote,
}

impl PaneSide {
    pub const fn index(self) -> usize {
        match self {
            Self::Local => 0,
            Self::Remote => 1,
        }
    }
}

/// A sort key with a direction, written `"name"` or `"-name"`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SortSpec {
    pub key: SortKey,
    pub reverse: bool,
}

impl Default for SortSpec {
    fn default() -> Self {
        Self {
            key: SortKey::Name,
            reverse: false,
        }
    }
}

impl<'de> Deserialize<'de> for SortSpec {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let raw = String::deserialize(deserializer)?;
        let (reverse, name) = match raw.strip_prefix('-') {
            Some(rest) => (true, rest),
            None => (false, raw.as_str()),
        };
        let key = match name {
            "name" => SortKey::Name,
            "size" => SortKey::Size,
            "modified" => SortKey::Modified,
            "extension" => SortKey::Extension,
            other => {
                return Err(serde::de::Error::custom(format!(
                    "unknown sort key {other:?} (expected name, size, modified or extension, \
                     optionally prefixed with - to reverse)"
                )))
            }
        };
        Ok(Self { key, reverse })
    }
}

impl Serialize for SortSpec {
    /// Back to the `"-modified"` form it was read from, so a dumped config can
    /// be pasted straight back into `config.toml`.
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        let prefix = if self.reverse { "-" } else { "" };
        serializer.serialize_str(&format!("{prefix}{}", self.key.name()))
    }
}

/// What a listing is ordered by.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SortKey {
    Name,
    Size,
    Modified,
    Extension,
}

impl SortKey {
    pub const ALL: [Self; 4] = [Self::Name, Self::Size, Self::Modified, Self::Extension];

    pub const fn name(self) -> &'static str {
        match self {
            Self::Name => "name",
            Self::Size => "size",
            Self::Modified => "modified",
            Self::Extension => "extension",
        }
    }

    /// The next key, for [`crate::keys::Action::CycleSort`].
    pub fn next(self) -> Self {
        let i = Self::ALL.iter().position(|k| *k == self).unwrap_or(0);
        Self::ALL[(i + 1) % Self::ALL.len()]
    }
}

impl std::fmt::Display for SortKey {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.name())
    }
}

/// `[sync_browse]`
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields, default)]
pub struct SyncBrowse {
    pub enabled: bool,
    pub leader: Leader,
    pub on_missing: OnMissing,
    pub union_view: bool,
}

impl Default for SyncBrowse {
    fn default() -> Self {
        Self {
            enabled: false,
            leader: Leader::Focused,
            on_missing: OnMissing::Ghost,
            union_view: false,
        }
    }
}

/// Which pane's navigation drives the other.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Leader {
    Focused,
    Local,
    Remote,
}

/// What the follower pane does when the counterpart directory is absent.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum OnMissing {
    /// Show a placeholder but remember the virtual path, so going back up
    /// re-couples the panes. The default, and the reason synchronized
    /// browsing here does not desync permanently.
    Ghost,
    /// Hold position and flag the panes as desynced.
    Stay,
    /// Create the directory.
    Create,
    /// Ask each time.
    Ask,
}

/// `[editor]`
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields, default)]
pub struct Editor {
    /// What to run, overriding `$VISUAL` and `$EDITOR`.
    ///
    /// A list rather than a string, for the reason `[zide] hide_command` is:
    /// splitting one into a program and its arguments takes a shell, and
    /// lazysync has none to offer. Empty by default, which means the
    /// environment decides -- `$VISUAL`, then `$EDITOR`, each split on
    /// whitespace because that is the convention those variables already
    /// follow (`code -w`, `nvim -u NONE`). An editor whose *path* contains a
    /// space is what this list is for.
    pub command: Vec<String>,

    /// Refuse to open anything larger than this, in bytes. 0 disables.
    ///
    /// Editing a remote file downloads it first. Without a ceiling, `e` on a
    /// 4 GB database dump is a long silent wait ending in an editor that
    /// cannot open it either -- so the refusal happens before the transfer
    /// rather than after.
    pub max_bytes: u64,

    /// Send a file that is not text to the desktop handler instead.
    ///
    /// On by default, because the failure it prevents is loud and the one it
    /// causes is not: a JPEG opened in a text editor is a screenful of
    /// binary and a real chance of saving it back mangled, where a JPEG sent
    /// to the image viewer is what anybody meant.
    ///
    /// Turn it **off** if your editor is one you want binaries in -- a hex
    /// editor is the obvious case, and this would otherwise make it
    /// unreachable from the key that is supposed to run it.
    ///
    /// Only reachable for a *local* file. A remote one has no desktop
    /// handler to go to without leaving a copy somewhere nothing owns; see
    /// `App::prepare_edit`.
    pub text_only: bool,
}

impl Default for Editor {
    fn default() -> Self {
        Self {
            command: Vec::new(),
            // Ten megabytes: far past any source file, far short of the
            // archives and dumps that share a directory with them.
            max_bytes: 10 * 1024 * 1024,
            text_only: true,
        }
    }
}

/// `[connection]`
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields, default)]
pub struct Connection {
    /// Seconds between liveness pings on an idle remote pane; 0 turns it off.
    ///
    /// An SFTP or FTP server closes an idle session on its own schedule --
    /// `ClientAliveInterval` on OpenSSH, a plain idle timeout on most FTP
    /// daemons, and commonly a middlebox between the two with opinions of its
    /// own. lazysync then holds a socket that is already gone, and finds out
    /// at the next keystroke.
    ///
    /// 60 seconds by default: comfortably inside the usual 120-300 second
    /// idle timeouts, and one `stat` per minute is nothing next to a
    /// directory listing. The ping only runs while a pane *has* a session and
    /// the application is otherwise idle.
    pub keepalive_secs: u64,

    /// Re-establish a dropped connection rather than reporting it.
    ///
    /// Only ever silent where the credential can be had again without the
    /// user: agent or key auth, or a password in the keyring. A connection
    /// whose password was typed once and deliberately not stored cannot be
    /// reopened behind your back, and says so instead -- see
    /// `App::reconnect`.
    pub auto_reconnect: bool,

    /// Seconds a remote socket may go silent before it is called dead; 0
    /// waits for ever.
    ///
    /// Not the time an operation is allowed to take -- it is how long a read
    /// or a write may make *no progress at all*. A transfer that keeps
    /// delivering bytes never trips it however long it runs.
    ///
    /// This is the setting that stops a hang. FTP negotiates a second
    /// connection for every listing and every transfer, and a server can
    /// accept that connection and then never speak on it: the TCP handshake
    /// completes, so the client has no reason to think anything is wrong, and
    /// a blocking read on it waits for ever. A firewall that drops the data
    /// port while leaving the control port alone produces exactly this, and
    /// so does an FTPS server whose data channel will not negotiate TLS.
    ///
    /// 30 seconds by default, which is long enough for a congested
    /// intercontinental link to answer and short enough that a wedged one
    /// reports while you are still looking at it.
    pub timeout_secs: u64,

    /// Allow protocols that send the password and the files in the clear.
    ///
    /// **Off by default**, which means plain `ftp://` is refused: it is not
    /// offered when adding a connection, and a bookmark that already names it
    /// -- hand-written, imported, or made before this setting existed -- is
    /// refused at the moment it is opened rather than only hidden from a
    /// menu. A setting that filtered a list and let the connection through
    /// anyway would be decoration.
    ///
    /// The refusal names this setting, because "no" without "and here is how
    /// to say yes" is how people end up editing the wrong file. Legacy
    /// servers that speak nothing else are a real thing, and this is the
    /// switch for them.
    ///
    /// See [`crate::connection::Protocol::is_insecure`] for what counts and
    /// why -- in particular why FTPS, SFTP and SCP do not.
    pub allow_insecure: bool,
}

impl Default for Connection {
    fn default() -> Self {
        Self {
            keepalive_secs: 60,
            auto_reconnect: true,
            timeout_secs: 30,
            allow_insecure: false,
        }
    }
}

impl Connection {
    /// The ping interval, or `None` when it is switched off.
    pub const fn keepalive(&self) -> Option<Duration> {
        if self.keepalive_secs == 0 {
            None
        } else {
            Some(Duration::from_secs(self.keepalive_secs))
        }
    }

    /// The stall timeout, or `None` to wait for ever.
    ///
    /// Named for the per-socket case, which is most of what it does, but it
    /// also sets the deadline on opening an FTP session -- scaled, see
    /// `vfs::ftp::OPEN_TIMEOUT_FACTOR`. `None` there means the same thing it
    /// means here, and is the behaviour that made a silent server hang the
    /// application.
    pub const fn timeout(&self) -> Option<Duration> {
        if self.timeout_secs == 0 {
            None
        } else {
            Some(Duration::from_secs(self.timeout_secs))
        }
    }
}

/// `[zide]`
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields, default)]
pub struct Zide {
    pub auto_open_bookmark: bool,
    pub r#match: ZideMatch,

    /// What to run for [`crate::keys::Action::Hide`]: the command that puts
    /// the popup away and leaves lazysync running behind it.
    ///
    /// A list rather than a string, because a string would need a shell to
    /// split it and lazysync does not have one to offer. `["zellij",
    /// "action", "hide-floating-panes"]` is the zellij pairing; a different
    /// multiplexer gets its own line, and nothing is detected or guessed.
    ///
    /// Empty by default, which is the honest default: the only program that
    /// can hide this window is the one that opened it, and lazysync does not
    /// know what that was. Pressing `Hide` with this empty says so rather
    /// than doing nothing.
    ///
    /// It is waited for, and its output is captured rather than printed --
    /// anything written to the terminal would land on top of the TUI. So it
    /// has to be a command that returns promptly; `zellij action` does.
    pub hide_command: Vec<String>,
}

impl Default for Zide {
    fn default() -> Self {
        Self {
            auto_open_bookmark: true,
            r#match: ZideMatch::Ancestor,
            hide_command: Vec::new(),
        }
    }
}

/// How the working directory is matched against bookmark local paths.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ZideMatch {
    /// Exact match first, then the deepest `local_path` that is a prefix of
    /// the working directory.
    Ancestor,
    /// Only an exact match counts.
    Exact,
    Off,
}

/// `[compare]`
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields, default)]
pub struct Compare {
    pub method: CompareMethod,
    /// Timestamps differing by less than this are equal. Not zero by default:
    /// filesystems and protocols disagree about granularity (FAT stores 2s,
    /// some SFTP servers 1s), and a zero tolerance is the usual reason a sync
    /// wants to re-copy a tree that has not changed.
    pub mtime_tolerance_secs: u64,
    pub use_provider_hash: bool,
}

impl Default for Compare {
    fn default() -> Self {
        Self {
            method: CompareMethod::SizeMtime,
            mtime_tolerance_secs: 2,
            use_provider_hash: true,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CompareMethod {
    SizeMtime,
    Checksum,
    SizeOnly,
}

/// `[transfer]`
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields, default)]
pub struct Transfer {
    pub parallel: usize,
    /// KiB/s, 0 for unlimited.
    pub bandwidth_limit: u64,
    pub partial_suffix: String,
    pub resume: bool,
    pub preserve_mtime: bool,
    pub preserve_mode: bool,
}

impl Default for Transfer {
    fn default() -> Self {
        Self {
            parallel: 4,
            bandwidth_limit: 0,
            partial_suffix: ".lazysync-part".into(),
            resume: true,
            preserve_mtime: true,
            preserve_mode: true,
        }
    }
}

/// `[safety]`
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields, default)]
pub struct Safety {
    /// Where deletions go in mirror mode. Empty means real deletion.
    pub backup_dir: String,
    /// Abort rather than show a plan that would delete more than this
    /// fraction of the destination. The guard against a mistyped sync root.
    pub max_delete_fraction: f64,
    /// Abort above this many deletions. 0 disables.
    pub max_delete_files: usize,
    pub confirm_outside_root: bool,
    /// Paths that must never be written or removed, in gitignore syntax.
    ///
    /// Matched against a row's path *relative to the sync roots*, which is
    /// the side being changed -- so `.htaccess` protects it in whichever
    /// tree a plan would write to, in either direction.
    ///
    /// **Not `profiles.<name>.exclude`, which already hides files.** Two
    /// differences, and both are the point. An exclude is invisible: the file
    /// never reaches the walk, so a plan cannot tell you what it nearly did.
    /// A protected row is *shown*, marked, and refused -- which is the
    /// difference between a list you maintain and a thing that teaches you
    /// what it stopped. And an exclude only applies when a profile is
    /// selected, while this is read on every plan from every screen,
    /// including `lazysync sync` from cron. A rail that holds only when you
    /// remember to choose it is not a rail.
    ///
    /// Deletions count. A mirror removing production's `.htaccess` is
    /// exactly as bad as overwriting it, and reads less like an accident.
    ///
    /// An unparsable pattern is refused at startup rather than skipped: a
    /// protect list that silently does nothing is the failure this exists to
    /// prevent, wearing the costume of a clean run.
    pub protect: Vec<String>,

    /// Suffix for the losing side of a conflict resolved with "keep both".

    ///
    /// The displaced file is renamed to `<name><suffix>` next to itself rather
    /// than deleted, so nothing is lost -- and the winner then propagates to
    /// both sides, which is what makes the pair *converge*. Keeping each
    /// side's own version at the original name would leave the two
    /// permanently different, and every later sync would raise the same
    /// conflict again.
    pub conflict_suffix: String,
}

impl Default for Safety {
    fn default() -> Self {
        Self {
            backup_dir: ".lazysync-backup".into(),
            max_delete_fraction: 0.25,
            max_delete_files: 0,
            confirm_outside_root: true,
            protect: Vec::new(),
            conflict_suffix: ".lazysync-conflict".into(),
        }
    }
}

/// `[archive]`
///
/// What an archive is, and why it is not called a backup or a snapshot, is
/// settled in [`crate::archive`]. These are the knobs over it.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields, default)]
pub struct Archive {
    /// Where archives are kept. Empty means the default under the data
    /// directory -- see [`Self::resolved_dir`].
    ///
    /// It must not sit inside a tree you archive: an archive of a directory
    /// containing the archives would copy every earlier one into the newest,
    /// and a mirror would then sync them. `App::take_archive` refuses that
    /// outright rather than producing it, which is the same call
    /// `safety`'s backup directory made by being excluded from planning.
    pub dir: PathBuf,

    /// Hardlink files that have not changed since the newest complete archive
    /// of the same tree, instead of copying them again.
    ///
    /// On, because without it thirteen archives of one site cost thirteen
    /// copies, which is the practice this feature replaces. Turn it off and
    /// every archive is an independent tree, which is slower, larger, and
    /// immune to anything that writes an archived file in place.
    pub dedup: bool,

    /// Drop the write bits on archived files once they are written.
    ///
    /// **Off**, after measuring what it does to a restore. A hardlinked file
    /// is the *same file* in every archive holding it, so an editor writing
    /// in place would rewrite history in all of them -- which is a real
    /// hazard and the reason this option exists. But the restore path
    /// preserves the source's mode, as every sync does, so archiving with
    /// this on and restoring hands back a tree of `0444` files: the site is
    /// recovered and cannot be edited. A certainty is worse than a hazard,
    /// and the hazard needs an editor that writes in place *and* someone
    /// pointing it at the archive.
    ///
    /// Turn it on where the store is somewhere other people reach, and know
    /// that what comes back out of it is read-only until you `chmod` it.
    pub read_only: bool,

    /// gitignore-syntax patterns excluded from archives.
    ///
    /// Deliberately not a sync profile's `exclude`, and empty rather than
    /// inherited: a sync excludes what the other side should not receive, an
    /// archive excludes what is not worth keeping, and those are different
    /// questions with different answers. A `node_modules` you would never
    /// upload may be exactly what makes an old archive runnable.
    pub exclude: Vec<String>,
}

impl Default for Archive {
    fn default() -> Self {
        Self {
            dir: PathBuf::new(),
            dedup: true,
            read_only: false,
            exclude: Vec::new(),
        }
    }
}

impl Archive {
    /// Where the archives actually go.
    ///
    /// `$XDG_DATA_HOME/lazysync/archives` rather than the state directory
    /// that holds the audit log and the bisync snapshots. Those are
    /// bookkeeping lazysync can rebuild or do without; an archive is the
    /// user's own data, is the largest thing lazysync writes, and is the one
    /// thing here that a backup of the home directory must not skip.
    pub fn resolved_dir(&self) -> PathBuf {
        if !self.dir.as_os_str().is_empty() {
            return self.dir.clone();
        }
        data_dir().join("archives")
    }
}

/// `[confirm]`
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields, default)]
pub struct Confirm {
    pub fold_skipped: bool,
    pub warn_dest_newer: bool,
    pub always_show: Vec<String>,
}

impl Default for Confirm {
    fn default() -> Self {
        Self {
            fold_skipped: true,
            warn_dest_newer: true,
            always_show: ["create", "overwrite", "delete", "conflict"]
                .map(String::from)
                .to_vec(),
        }
    }
}

/// `[profiles.<name>]`
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields, default)]
pub struct Profile {
    pub mode: SyncMode,
    pub executor: Executor,
    pub exclude: Vec<String>,
    pub respect_gitignore: bool,
    pub auto_confirm: bool,
    pub watch: Watch,
    pub debounce_ms: u64,
}

impl Default for Profile {
    fn default() -> Self {
        Self {
            mode: SyncMode::Push,
            executor: Executor::Auto,
            exclude: Vec::new(),
            respect_gitignore: false,
            auto_confirm: false,
            watch: Watch::Off,
            debounce_ms: 2000,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum SyncMode {
    Push,
    Pull,
    MirrorPush,
    MirrorPull,
    Bisync,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Executor {
    /// Pick the best available: rsync for ssh remotes when both ends have it,
    /// rclone for rclone remotes, native otherwise.
    Auto,
    Native,
    Rsync,
    Rclone,
}

impl Executor {
    pub const fn label(self) -> &'static str {
        match self {
            Self::Auto => "auto",
            Self::Native => "the native engine",
            Self::Rsync => "rsync",
            Self::Rclone => "rclone",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Watch {
    Off,
    /// Collect changes for `debounce_ms`, then show one plan.
    Batch,
    /// Apply without confirmation.
    Auto,
}

// ── Paths ───────────────────────────────────────────────────────────────────

/// `$XDG_CONFIG_HOME/lazysync`, or the dev override from `.envrc`.
pub fn config_dir() -> PathBuf {
    if let Some(dir) = std::env::var_os("LAZYSYNC_DEV_CONFIG_DIR") {
        return PathBuf::from(dir);
    }
    dirs::config_dir()
        .unwrap_or_else(|| PathBuf::from("."))
        .join("lazysync")
}

/// `$XDG_STATE_HOME/lazysync`, for logs, session state and bisync snapshots.
pub fn state_dir() -> PathBuf {
    if let Some(dir) = std::env::var_os("LAZYSYNC_DEV_STATE_DIR") {
        return PathBuf::from(dir);
    }
    dirs::state_dir()
        .or_else(dirs::data_local_dir)
        .unwrap_or_else(|| PathBuf::from("."))
        .join("lazysync")
}

/// `$XDG_DATA_HOME/lazysync`, for what the user would be upset to lose.
///
/// Separate from [`state_dir`] on the one distinction that matters when a
/// home directory is backed up selectively: the state directory holds the
/// audit log and the bisync snapshots, which lazysync can rebuild or carry on
/// without, while this holds archives -- copies of trees that exist nowhere
/// else by the time anybody wants one.
pub fn data_dir() -> PathBuf {
    if let Some(dir) = std::env::var_os("LAZYSYNC_DEV_DATA_DIR") {
        return PathBuf::from(dir);
    }
    dirs::data_dir()
        .unwrap_or_else(|| PathBuf::from("."))
        .join("lazysync")
}

pub fn config_path() -> PathBuf {
    config_dir().join("config.toml")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn empty_config_equals_defaults() {
        let parsed: Config = toml::from_str("").unwrap();
        assert_eq!(parsed.chord_timeout_ms, Config::default().chord_timeout_ms);
        assert_eq!(parsed.sync_browse.on_missing, OnMissing::Ghost);
        assert_eq!(parsed.compare.mtime_tolerance_secs, 2);
    }

    /// The shipped example must stay loadable, or it documents a schema the
    /// parser does not accept.
    #[test]
    fn the_shipped_example_config_parses() {
        let text = include_str!("../../config.example.toml");
        let parsed: Config = toml::from_str(text)
            .expect("config.example.toml should parse against the current schema");

        // And it should describe the defaults it claims to.
        let defaults = Config::default();
        assert_eq!(parsed.chord_timeout_ms, defaults.chord_timeout_ms);
        assert_eq!(parsed.show_hidden, defaults.show_hidden);
        assert_eq!(parsed.dirs_first, defaults.dirs_first);
        assert_eq!(
            parsed.sync_browse.on_missing,
            defaults.sync_browse.on_missing
        );
        assert_eq!(parsed.zide.r#match, defaults.zide.r#match);
        assert_eq!(parsed.zide.hide_command, defaults.zide.hide_command);
        assert_eq!(parsed.compare.method, defaults.compare.method);
        assert_eq!(
            parsed.compare.mtime_tolerance_secs,
            defaults.compare.mtime_tolerance_secs
        );
        assert_eq!(
            parsed.safety.max_delete_fraction,
            defaults.safety.max_delete_fraction
        );
        assert_eq!(
            parsed.transfer.partial_suffix,
            defaults.transfer.partial_suffix
        );
    }

    /// Empty is the default and it means "nothing can hide this window",
    /// which the `Hide` action reports rather than acting on. A default that
    /// guessed at zellij would run a command nobody asked for on every
    /// machine where the guess was wrong.
    #[test]
    fn there_is_no_default_hide_command() {
        assert!(Config::default().zide.hide_command.is_empty());
    }

    /// A list of words, because the alternative is lazysync splitting a
    /// string the way a shell would and getting quoting wrong for free.
    #[test]
    fn a_hide_command_is_a_program_and_its_arguments() {
        let parsed: Config = toml::from_str(
            r#"
[zide]
hide_command = ["zellij", "action", "hide-floating-panes"]
"#,
        )
        .unwrap();

        assert_eq!(
            parsed.zide.hide_command,
            ["zellij", "action", "hide-floating-panes"]
        );
        // The rest of the section keeps its defaults rather than being
        // zeroed by the one field that was named.
        assert!(parsed.zide.auto_open_bookmark);
    }

    /// `lazysync config` exists so you can paste its output into
    /// `config.toml`. That is only true if it parses back to the same thing.
    #[test]
    fn a_dumped_config_parses_back_identically() {
        let original = Config::default();
        let rendered = toml::to_string_pretty(&original).unwrap();
        let round_tripped: Config = toml::from_str(&rendered)
            .unwrap_or_else(|e| panic!("dumped config did not parse: {e}\n{rendered}"));

        assert_eq!(round_tripped.sort, original.sort);
        assert_eq!(round_tripped.default_pane, original.default_pane);
        assert_eq!(round_tripped.chord_timeout_ms, original.chord_timeout_ms);
        assert_eq!(
            round_tripped.sync_browse.on_missing,
            original.sync_browse.on_missing
        );
        assert_eq!(round_tripped.compare.method, original.compare.method);
        assert_eq!(round_tripped.theme.preset, original.theme.preset);
    }

    /// And with a theme override in place, since colours have their own
    /// serializer.
    #[test]
    fn a_dumped_config_round_trips_theme_overrides() {
        let config: Config = toml::from_str(
            r##"
            [theme]
            preset = "nord"
            [theme.colors]
            border_focused = "#fabd2f"
            danger = "bright-red"
            "##,
        )
        .unwrap();

        let rendered = toml::to_string_pretty(&config).unwrap();
        let again: Config = toml::from_str(&rendered).unwrap();

        let before = config.theme.palette().unwrap();
        let after = again.theme.palette().unwrap();
        assert_eq!(before, after);
    }

    #[test]
    fn a_typo_in_a_key_is_an_error_rather_than_silence() {
        let err = toml::from_str::<Config>("max_delete_fraciton = 0.9")
            .expect_err("unknown keys must not be ignored");
        assert!(err.to_string().contains("max_delete_fraciton"), "{err}");
    }

    #[test]
    fn sort_spec_parses_a_reverse_prefix() {
        #[derive(Deserialize)]
        struct Wrapper {
            sort: SortSpec,
        }

        let w: Wrapper = toml::from_str(r#"sort = "-modified""#).unwrap();
        assert_eq!(w.sort.key, SortKey::Modified);
        assert!(w.sort.reverse);

        let w: Wrapper = toml::from_str(r#"sort = "size""#).unwrap();
        assert_eq!(w.sort.key, SortKey::Size);
        assert!(!w.sort.reverse);
    }

    #[test]
    fn an_unknown_sort_key_names_the_valid_ones() {
        let err = toml::from_str::<Config>(r#"sort = "mtime""#).unwrap_err();
        let msg = err.to_string();
        assert!(msg.contains("mtime"), "{msg}");
        assert!(msg.contains("modified"), "{msg}");
    }

    #[test]
    fn keybindings_in_config_resolve_over_the_defaults() {
        let config: Config = toml::from_str(
            r#"
            [keys.browser]
            extra = [
                ["Quit", "x"],
                ["MoveTop", ["g", "h"]],
                ["Checksum", { key = "c", mod = ["Ctrl"] }],
            ]
            "#,
        )
        .unwrap();

        let maps = config.keymaps();
        let browser = maps.get(Mode::Browser);

        use crate::keys::{Action, Key, Mode, ModifiedKey, Resolution};
        assert_eq!(
            browser.resolve(&[ModifiedKey::plain(Key::Char('x'))]),
            Resolution::Exact(Action::Quit)
        );
        assert_eq!(
            browser.resolve(&[ModifiedKey::ctrl('c')]),
            Resolution::Exact(Action::Checksum)
        );
        // The default `j` survives an unrelated override.
        assert_eq!(
            browser.resolve(&[ModifiedKey::plain(Key::Char('j'))]),
            Resolution::Exact(Action::MoveDown)
        );
    }

    #[test]
    fn an_unknown_action_name_is_an_error() {
        let err = toml::from_str::<Config>(
            r#"
            [keys.browser]
            extra = [["Teleport", "t"]]
            "#,
        )
        .unwrap_err();
        assert!(err.to_string().contains("Teleport"), "{err}");
    }

    #[test]
    fn an_unknown_mode_is_an_error() {
        let err = toml::from_str::<Config>(
            r#"
            [keys.browsr]
            extra = [["Quit", "q"]]
            "#,
        )
        .unwrap_err();
        assert!(err.to_string().contains("browsr"), "{err}");
    }
}
