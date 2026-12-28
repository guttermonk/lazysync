//! Keeping a tree as it was at a moment, with a note saying why.
//!
//! # Why a third word
//!
//! lazysync already stores two things that sound like this one, and calling
//! this a backup or a snapshot would make all three ambiguous in the README,
//! the key bar and the audit log. Each word does one job:
//!
//! | Word | What it is | Lifetime | Restorable |
//! | --- | --- | --- | --- |
//! | backup | what one plan displaced -- `safety.backup_dir` | until the next run over the same tree | by hand, out of the directory |
//! | snapshot | what both sides of a bisync last agreed on -- [`crate::sync::state`] | until the next bisync | no; it is not file content |
//! | archive | a tree as it was at a moment, with a note | until you delete it | yes, through the planner |
//!
//! The precedent for labouring a label is `sm`, which is called *mirror push*
//! rather than *mirror* because a reader deciding which key to press needs to
//! know which direction gets deleted. Same standard here: a "backup" that
//! outlives the run and a "backup" that does not are two features one word
//! would hide.
//!
//! And none of the four sync modes is this. `sp`, `sl`, `sm` and `sb` all
//! move one tree *toward another tree*; an archive preserves a moment, which
//! is the gap.
//!
//! # Layout
//!
//! ```text
//! <archive.dir>/
//!   20261227-140311-sandbox/
//!     meta.json      the note, the root, when, how much, and whether it finished
//!     tree/          the copy
//! ```
//!
//! **One directory is the archive**, which is how the note cannot outlive the
//! data or be outlived by it: deleting an archive is one `remove_dir_all`.
//! A sidecar file beside the directory and a central index were both
//! considered and rejected for that window alone -- each needs a repair rule
//! for the orphan, and an index also has to be rewritten rather than
//! appended, so a crash while deleting one archive could lose the notes of
//! the others.
//!
//! `meta.json` sits *beside* `tree/` rather than inside it, so restoring an
//! archive never writes lazysync's bookkeeping into the user's tree.
//!
//! [`Meta::complete`] is written `false` first and flipped last. A cancelled
//! or failed archive is removed on the spot; the flag is for the case where
//! lazysync did not get the chance -- a crash, a full disk -- so the list can
//! show the remains as debris rather than offer half a tree as a restore
//! point.

pub mod write;

use std::{
    fs, io,
    path::{Path, PathBuf},
};

use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};

/// The file inside an archive directory that describes it.
const META: &str = "meta.json";

/// The subdirectory holding the copy itself.
const TREE: &str = "tree";

/// What one archive is, and what it cost.
///
/// Not `deny_unknown_fields`, unlike [`crate::bookmarks::Bookmark`]: nobody
/// hand-writes this file, so there is no typo to catch, and a field added by
/// a later lazysync must not make an archive unreadable by this one. Every
/// field added since the first version carries `#[serde(default)]` for the
/// same reason.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Meta {
    /// The directory name, recorded inside as well so a moved archive still
    /// knows what it was called.
    pub id: String,

    /// Why this copy was taken. The whole point of the feature, and editable
    /// afterwards -- correcting a note must not mean renaming a directory.
    #[serde(default)]
    pub note: String,

    /// The tree this is a copy of, and where [`crate::app::App`] restores it.
    pub root: PathBuf,

    pub created: DateTime<Utc>,

    #[serde(default)]
    pub files: usize,
    #[serde(default)]
    pub dirs: usize,
    /// Apparent size of the copy: what it would cost with no sharing.
    #[serde(default)]
    pub bytes: u64,

    /// How many files were hardlinked to an earlier archive instead of
    /// copied, and how many bytes that saved.
    #[serde(default)]
    pub linked: usize,
    #[serde(default)]
    pub linked_bytes: u64,

    /// Why nothing was linked, when nothing was.
    ///
    /// Recorded rather than inferred from `linked == 0`, which is also what a
    /// first archive looks like. The reason the feature exists is that
    /// thirteen near-identical trees should not cost thirteen trees, so a run
    /// that quietly stopped deduplicating would be the failure worth naming.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub dedup_unavailable: Option<String>,

    /// Symlinks are not copied -- see [`write::write`] -- and this is how
    /// many were passed over.
    #[serde(default)]
    pub symlinks_skipped: usize,

    /// Whether the copy finished.
    pub complete: bool,

    /// Which store this was read out of.
    ///
    /// Supplied by whoever read it, never written to disk -- `skip` rather
    /// than `skip_serializing_if`, like `Bookmark::builtin`, because a value
    /// read back from `meta.json` could disagree with the directory the file
    /// was actually found in, and then deleting one archive would remove
    /// another.
    ///
    /// It exists because a bookmark may name its own store
    /// (`Bookmark::archive_dir`), so the list on screen is a union of
    /// several. An id alone stopped being enough to say which archive is
    /// meant the moment that became possible.
    #[serde(skip)]
    pub store: PathBuf,
}

impl Meta {
    /// One line for the archive list.
    pub fn summary(&self) -> String {
        let note = if self.note.trim().is_empty() {
            "(no note)".to_string()
        } else {
            self.note.clone()
        };

        if !self.complete {
            return format!(
                "{}  INCOMPLETE  {note}",
                crate::ui::format_time(self.created)
            );
        }

        format!("{}  {note}", crate::ui::format_time(self.created))
    }

    /// What the copy occupies that is not shared with another archive.
    pub const fn unshared_bytes(&self) -> u64 {
        self.bytes.saturating_sub(self.linked_bytes)
    }
}

/// A directory full of archives.
pub struct Store {
    dir: PathBuf,
}

impl Store {
    pub const fn new(dir: PathBuf) -> Self {
        Self { dir }
    }

    /// The store the config names, or the default under the data directory.
    pub fn from_config(config: &crate::config::Archive) -> Self {
        Self::new(config.resolved_dir())
    }

    pub fn dir(&self) -> &Path {
        &self.dir
    }

    pub fn path_of(&self, id: &str) -> PathBuf {
        self.dir.join(id)
    }

    /// Where the copy lives inside an archive.
    pub fn tree_of(&self, id: &str) -> PathBuf {
        self.path_of(id).join(TREE)
    }

    pub fn meta_of(&self, id: &str) -> PathBuf {
        self.path_of(id).join(META)
    }

    /// Every archive, newest first.
    ///
    /// A directory whose `meta.json` cannot be read is skipped rather than
    /// failing the listing: one unreadable archive must not hide the other
    /// twelve, which is the same reasoning as the audit log's damaged line.
    pub fn list(&self) -> Vec<Meta> {
        let Ok(entries) = fs::read_dir(&self.dir) else {
            return Vec::new();
        };

        let mut found: Vec<Meta> = entries
            .filter_map(Result::ok)
            .filter_map(|entry| {
                let id = entry.file_name().to_string_lossy().into_owned();
                self.read_meta(&id).ok()
            })
            .collect();

        found.sort_by(|a, b| b.created.cmp(&a.created).then_with(|| a.id.cmp(&b.id)));
        found
    }

    pub fn read_meta(&self, id: &str) -> io::Result<Meta> {
        let text = fs::read_to_string(self.meta_of(id))?;
        let mut meta: Meta = serde_json::from_str(&text).map_err(io::Error::other)?;
        // Stamped from where it was found rather than trusted from the file.
        meta.store = self.dir.clone();
        Ok(meta)
    }

    pub fn write_meta(&self, meta: &Meta) -> io::Result<()> {
        let text = serde_json::to_string_pretty(meta).map_err(io::Error::other)?;
        fs::write(self.meta_of(&meta.id), text)
    }

    /// The archive a new copy of `root` should hardlink against.
    ///
    /// The newest *complete* one of the same tree, **in this store**. A
    /// bookmark that names its own store starts that store's sharing from
    /// scratch, which is the honest reading of having asked for a separate
    /// place: the two directories may be on different filesystems, where a
    /// link between them cannot exist at all.
    ///
    /// An incomplete archive is not a baseline either: half its files are
    /// missing and the rest would be linked against a tree nobody can
    /// restore.
    pub fn newest_complete_for(&self, root: &Path) -> Option<Meta> {
        self.list()
            .into_iter()
            .find(|meta| meta.complete && meta.root == root)
    }

    /// Create the directory and its incomplete metadata, and return it.
    ///
    /// The metadata is written *before* the copy starts, so an archive that
    /// dies half way is identifiable as one rather than looking like a small
    /// tree that finished.
    pub fn begin(&self, root: &Path, note: &str, at: DateTime<Utc>) -> io::Result<Meta> {
        fs::create_dir_all(&self.dir)?;

        let meta = Meta {
            id: self.unique_id(root, at),
            note: note.to_owned(),
            root: root.to_path_buf(),
            created: at,
            files: 0,
            dirs: 0,
            bytes: 0,
            linked: 0,
            linked_bytes: 0,
            dedup_unavailable: None,
            symlinks_skipped: 0,
            complete: false,
            store: self.dir.clone(),
        };

        fs::create_dir_all(self.tree_of(&meta.id))?;
        self.write_meta(&meta)?;
        Ok(meta)
    }

    /// Remove an archive: the copy and the note, in one call.
    pub fn delete(&self, id: &str) -> io::Result<()> {
        // Archived files have their write bits dropped, which stops an editor
        // mutating every archive that shares the inode. It does not stop
        // this: removing a file needs write permission on its *directory*,
        // and those are left alone.
        fs::remove_dir_all(self.path_of(id))
    }

    /// Replace the note, leaving everything else -- the id above all.
    ///
    /// The id is the timestamp of the copy, not a description of it. Encoding
    /// the note in the name is what made correcting one mean renaming a
    /// directory, which is the practice this feature replaces.
    pub fn set_note(&self, id: &str, note: &str) -> io::Result<()> {
        let mut meta = self.read_meta(id)?;
        meta.note = note.to_owned();
        self.write_meta(&meta)
    }

    /// A directory name no other archive has.
    fn unique_id(&self, root: &Path, at: DateTime<Utc>) -> String {
        let base = format!("{}-{}", at.format("%Y%m%d-%H%M%S"), slug(root));

        if !self.path_of(&base).exists() {
            return base;
        }
        (2..)
            .map(|n| format!("{base}-{n}"))
            .find(|candidate| !self.path_of(candidate).exists())
            // The range is unbounded, so some candidate always succeeds.
            .unwrap_or(base)
    }
}

/// The tree's own name, reduced to something a directory name can hold.
///
/// Not the note: a note is prose, it can be edited, and it is the thing this
/// feature exists to stop encoding in a filename. The root's basename is
/// there so `ls` on the store is readable, and nothing reads it back.
fn slug(root: &Path) -> String {
    let name: String = root
        .file_name()
        .map(|name| name.to_string_lossy().into_owned())
        .unwrap_or_default()
        .chars()
        .map(|ch| {
            if ch.is_ascii_alphanumeric() {
                ch.to_ascii_lowercase()
            } else {
                '-'
            }
        })
        .collect();

    let trimmed = name.trim_matches('-').to_owned();
    if trimmed.is_empty() {
        // `/` and `C:\` have no basename, and a bare timestamp is still a
        // usable name.
        "root".to_owned()
    } else {
        trimmed
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn store() -> (tempfile::TempDir, Store) {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::new(dir.path().join("archives"));
        (dir, store)
    }

    fn at(secs: i64) -> DateTime<Utc> {
        DateTime::from_timestamp(1_700_000_000 + secs, 0).unwrap()
    }

    #[test]
    fn a_root_name_becomes_a_usable_directory_name() {
        assert_eq!(
            slug(Path::new("/home/greg/sandbox subdomain")),
            "sandbox-subdomain"
        );
        assert_eq!(slug(Path::new("/srv/www")), "www");
        assert_eq!(
            slug(Path::new("/")),
            "root",
            "no basename, but still a name"
        );
    }

    /// The id is the moment, not the note. Correcting a note must not move
    /// the archive, which is the whole complaint about naming folders.
    #[test]
    fn editing_the_note_leaves_the_id_alone() {
        let (_dir, store) = store();
        let meta = store
            .begin(Path::new("/srv/www"), "before the rewrite", at(0))
            .unwrap();

        store.set_note(&meta.id, "pre-responsive design").unwrap();

        let reread = store.read_meta(&meta.id).unwrap();
        assert_eq!(reread.id, meta.id);
        assert_eq!(reread.note, "pre-responsive design");
    }

    #[test]
    fn two_archives_in_the_same_second_do_not_collide() {
        let (_dir, store) = store();
        let first = store.begin(Path::new("/srv/www"), "", at(0)).unwrap();
        let second = store.begin(Path::new("/srv/www"), "", at(0)).unwrap();

        assert_ne!(first.id, second.id);
        assert!(store.path_of(&first.id).is_dir());
        assert!(store.path_of(&second.id).is_dir());
    }

    /// Deleting is one call on one directory, so there is no window in which
    /// a note outlives its copy or the other way round.
    #[test]
    fn deleting_takes_the_note_with_the_copy() {
        let (_dir, store) = store();
        let meta = store.begin(Path::new("/srv/www"), "a note", at(0)).unwrap();
        fs::write(store.tree_of(&meta.id).join("index.html"), "hi").unwrap();

        store.delete(&meta.id).unwrap();

        assert!(!store.meta_of(&meta.id).exists(), "the note is gone");
        assert!(!store.tree_of(&meta.id).exists(), "and so is the copy");
        assert!(store.list().is_empty(), "with nothing orphaned behind it");
    }

    #[test]
    fn archives_are_listed_newest_first() {
        let (_dir, store) = store();
        let old = store.begin(Path::new("/srv/www"), "old", at(0)).unwrap();
        let new = store.begin(Path::new("/srv/www"), "new", at(60)).unwrap();

        let listed = store.list();
        assert_eq!(listed.len(), 2);
        assert_eq!(
            listed[0].id, new.id,
            "a list read from the top is read newest first"
        );
        assert_eq!(listed[1].id, old.id);
    }

    /// An archive that died half way is not a baseline to link against: most
    /// of its files are missing, and the ones that are not cannot be restored
    /// as a tree.
    #[test]
    fn dedup_links_against_the_newest_complete_archive_of_the_same_tree() {
        let (_dir, store) = store();

        let mut done = store.begin(Path::new("/srv/www"), "", at(0)).unwrap();
        done.complete = true;
        store.write_meta(&done).unwrap();

        // Newer, same tree, never finished.
        store.begin(Path::new("/srv/www"), "", at(60)).unwrap();
        // Newer still, finished, but a different tree.
        let mut other = store.begin(Path::new("/srv/other"), "", at(120)).unwrap();
        other.complete = true;
        store.write_meta(&other).unwrap();

        let base = store.newest_complete_for(Path::new("/srv/www")).unwrap();
        assert_eq!(base.id, done.id);
    }

    /// A field added later must not make an older archive unreadable, so the
    /// optional ones have defaults rather than being required.
    #[test]
    fn a_meta_file_from_an_older_version_still_loads() {
        let (_dir, store) = store();
        fs::create_dir_all(store.path_of("20261227-140311-www")).unwrap();
        fs::write(
            store.meta_of("20261227-140311-www"),
            r#"{"id":"20261227-140311-www","root":"/srv/www","created":"2026-12-27T14:03:11Z","complete":true}"#,
        )
        .unwrap();

        let meta = store.read_meta("20261227-140311-www").unwrap();
        assert_eq!(
            meta.note, "",
            "a missing note is an empty one, not an error"
        );
        assert_eq!(meta.files, 0);
        assert!(meta.complete);
    }

    /// The round trip the bookmark file taught us to pin: a value written by
    /// lazysync has to come back as itself.
    #[test]
    fn meta_round_trips_through_json() {
        let (_dir, store) = store();
        let mut meta = store
            .begin(Path::new("/srv/www"), "pre-responsive design", at(0))
            .unwrap();
        meta.files = 1_204;
        meta.bytes = 2_800_000_000;
        meta.linked = 1_190;
        meta.linked_bytes = 2_700_000_000;
        meta.symlinks_skipped = 2;
        meta.dedup_unavailable = Some("the store is on another filesystem".into());
        meta.complete = true;

        store.write_meta(&meta).unwrap();
        assert_eq!(store.read_meta(&meta.id).unwrap(), meta);
    }

    #[test]
    fn an_unnoted_archive_says_so_rather_than_showing_a_blank() {
        let (_dir, store) = store();
        let mut meta = store.begin(Path::new("/srv/www"), "   ", at(0)).unwrap();
        meta.complete = true;
        assert!(meta.summary().contains("(no note)"));

        meta.complete = false;
        assert!(
            meta.summary().contains("INCOMPLETE"),
            "debris is labelled as debris"
        );
    }
}
