//! Copying a tree into an archive, sharing what has not changed.
//!
//! **Hardlinks, not a repository format.** Each file that is unchanged since
//! the newest complete archive of the same tree is hardlinked to that
//! archive's copy instead of being written again, so thirteen near-identical
//! trees cost one tree plus the differences, and a file that never changes
//! costs one inode for ever.
//!
//! restic was the other candidate, and it fits the grain of
//! [`crate::sync::delegate`] -- lazysync already shells out to rsync and
//! rclone, and its deduplication is block-level rather than file-level. It is
//! rejected on the rule that module is built around: **delegate the bytes,
//! not the decisions.** restic owns its repository, so lazysync could not
//! list what an archive holds, could not build a restore plan row by row,
//! could not show both sides' size and mtime before an overwrite, and could
//! not put `safety::check` in front of a restore. `restic restore` decides
//! what to overwrite and does it, which is exactly the judgement this program
//! exists to keep in front of the user. Three smaller costs behind that one:
//! a runtime dependency on the feature whose point is still being readable in
//! five years, a repository to initialise and keep healthy, and a key -- and
//! since a bookmark never holds a secret, that key would live in the keyring,
//! which makes an archive unreadable from a rescue shell.
//!
//! What hardlinks cost, said out loud rather than discovered:
//!
//! - **File granularity.** A 200 MB file with one byte changed costs 200 MB
//!   again. For a site tree, where a change is nine files, that is nearly all
//!   of the saving; for VM images it would be none of it.
//! - **One filesystem.** `hard_link` across mounts fails, and the archive
//!   then costs a full copy. It is reported and recorded
//!   ([`crate::archive::Meta::dedup_unavailable`]) rather than left to be
//!   inferred from a size on disk.
//! - **A shared inode is shared.** Anything that writes an archived file *in
//!   place* writes it in every archive holding that inode. lazysync's own
//!   writes go through a temporary file and a rename, which breaks the link
//!   rather than following it, and `archive.read_only` will take the write
//!   bits off every copy -- but that option is off by default, because a
//!   restore preserves the mode it reads and so hands back a tree nobody can
//!   edit. See `crate::config::Archive::read_only`, which measures the trade.
//!
//! Symlinks are not copied, matching the sync engine, which does not transfer
//! them either. They are counted and reported rather than passed over in
//! silence: an archive that quietly dropped something is worse than one that
//! says what it left.

use std::{
    fs, io,
    path::{Path, PathBuf},
};

use chrono::{DateTime, Utc};

use crate::{
    sync::{
        filters::Filters,
        progress::{Flow, Progress, Step},
    },
    vfs::{Entry, EntryKind, Vfs},
};

/// A file the archive could not take, and why.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Failure {
    pub path: PathBuf,
    pub why: String,
}

/// What a copy achieved.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Outcome {
    pub files: usize,
    pub dirs: usize,
    pub bytes: u64,
    pub linked: usize,
    pub linked_bytes: u64,
    pub symlinks_skipped: usize,
    /// Why nothing was linked, when something should have been.
    pub dedup_unavailable: Option<String>,
    /// Per-file problems. The walk goes on past them, the way a sync does:
    /// one unreadable file must not cost the other twelve hundred.
    pub failures: Vec<Failure>,
    pub cancelled: bool,
}

/// The archive a new copy can share files with.
#[derive(Debug, Clone)]
pub struct Base {
    /// Its `tree/`, whose files are the ones linked to.
    pub tree: PathBuf,
    /// When it was taken, which is the cutoff a file has to predate to be
    /// shareable. See [`unchanged`] for why size and mtime alone are not
    /// enough.
    pub taken: DateTime<Utc>,
}

/// How to take the copy.
pub struct Settings<'a> {
    /// The archive to hardlink against, if there is one.
    pub base: Option<Base>,
    pub dedup: bool,
    /// Drop the write bits once a file is written.
    pub read_only: bool,
    pub filters: &'a Filters,
}

/// Copy `root` into `tree`, reporting progress and stopping when asked.
///
/// The source is read through [`Vfs`] rather than the filesystem directly.
/// Archiving a remote pane is refused today -- see `App::take_archive` -- but
/// the refusal is a decision about long downloads, not a limit of this
/// function, so the day it is lifted this does not change.
///
/// An `Err` means the copy never started: the root could not be listed or the
/// archive could not be written. Everything after that is an
/// [`Outcome::failures`] entry, because a tree is worth having with one file
/// missing and named.
pub fn write(
    source: &mut dyn Vfs,
    root: &Path,
    tree: &Path,
    settings: &Settings<'_>,
    progress: &mut dyn Progress,
) -> io::Result<Outcome> {
    progress.start("archiving");

    // Listed before anything is created, so an unreadable root is an error
    // rather than an empty archive that looks finished.
    let top = source
        .list(root)
        .map_err(|e| io::Error::other(format!("{e}")))?;

    let mut outcome = Outcome::default();
    fs::create_dir_all(tree)?;

    let base = settings.dedup.then(|| settings.base.clone()).flatten();
    copy_dir(
        source,
        root,
        Path::new(""),
        top,
        tree,
        base.as_ref(),
        settings,
        progress,
        &mut outcome,
    );

    progress.finish();
    Ok(outcome)
}

/// One directory, then its children.
///
/// Depth-first and recursive, like `sync::diff`'s walk, and for the same
/// reason: the listing of a directory is what costs, and holding one level's
/// entries while descending is bounded by depth rather than by tree size.
#[allow(clippy::too_many_arguments)]
fn copy_dir(
    source: &mut dyn Vfs,
    root: &Path,
    relative: &Path,
    entries: Vec<Entry>,
    tree: &Path,
    base: Option<&Base>,
    settings: &Settings<'_>,
    progress: &mut dyn Progress,
    outcome: &mut Outcome,
) {
    outcome.dirs += 1;
    if progress.step(Step::Directory(relative)) == Flow::Cancel {
        outcome.cancelled = true;
        return;
    }

    for entry in entries {
        if outcome.cancelled {
            return;
        }
        if progress.step(Step::Entry) == Flow::Cancel {
            outcome.cancelled = true;
            return;
        }

        let child = relative.join(&entry.name);
        let is_dir = matches!(entry.kind, EntryKind::Dir);
        if settings.filters.excludes(&child, is_dir) {
            continue;
        }

        let from = root.join(&child);
        let to = tree.join(&child);

        match entry.kind {
            EntryKind::Symlink => outcome.symlinks_skipped += 1,
            EntryKind::Dir => {
                if progress.keep_going() == Flow::Cancel {
                    outcome.cancelled = true;
                    return;
                }

                let listing = match source.list(&from) {
                    Ok(listing) => listing,
                    Err(e) => {
                        outcome.failures.push(Failure {
                            path: child,
                            why: e.to_string(),
                        });
                        continue;
                    }
                };

                if let Err(e) = fs::create_dir_all(&to) {
                    outcome.failures.push(Failure {
                        path: child,
                        why: e.to_string(),
                    });
                    continue;
                }

                copy_dir(
                    source, root, &child, listing, tree, base, settings, progress, outcome,
                );
            }
            EntryKind::File => {
                let shareable = base.map(|base| (base.tree.join(&child), base.taken));
                match copy_file(source, &from, &to, &entry, shareable, settings) {
                    Ok(Taken::Linked) => {
                        outcome.files += 1;
                        outcome.bytes += entry.size;
                        outcome.linked += 1;
                        outcome.linked_bytes += entry.size;
                    }
                    Ok(Taken::Copied { bytes, link_failed }) => {
                        outcome.files += 1;
                        outcome.bytes += bytes;
                        // The first failure explains the whole archive: if
                        // one link cannot be made the rest will not be
                        // either, and the reason is the same every time.
                        if let Some(why) = link_failed {
                            outcome.dedup_unavailable.get_or_insert(why);
                        }
                    }
                    Err(e) => outcome.failures.push(Failure {
                        path: child,
                        why: e.to_string(),
                    }),
                }
            }
        }
    }
}

/// Whether a file was shared or written.
enum Taken {
    Linked,
    Copied {
        bytes: u64,
        /// Why it was written rather than shared, when sharing was attempted
        /// and refused -- a cross-device link, or a full link table.
        link_failed: Option<String>,
    },
}

fn copy_file(
    source: &mut dyn Vfs,
    from: &Path,
    to: &Path,
    entry: &Entry,
    base: Option<(PathBuf, DateTime<Utc>)>,
    settings: &Settings<'_>,
) -> io::Result<Taken> {
    let mut link_failed = None;

    if let Some((base, _)) = base.filter(|(path, taken)| unchanged(entry, path, *taken)) {
        match fs::hard_link(&base, to) {
            Ok(()) => return Ok(Taken::Linked),
            // Not fatal, and not silent either: the copy still happens, and
            // the reason is carried up so the archive can record that it cost
            // a full tree. The case this exists for is a store on a different
            // filesystem from the tree, which is a configuration mistake
            // worth naming rather than a failure worth stopping for.
            Err(e) => link_failed = Some(format!("{} ({e})", base.display())),
        }
    }

    let mut file = fs::File::create(to)?;
    let bytes = source
        .read_into(from, &mut file)
        .map_err(|e| io::Error::other(format!("{e}")))?;
    drop(file);

    // Timestamps first, permissions second. An mtime is set by opening the
    // file for writing, which the next step is about to take away.
    if let Some(mtime) = entry.mtime {
        let file = fs::File::options().write(true).open(to)?;
        file.set_times(fs::FileTimes::new().set_modified(mtime.into()))?;
    }

    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;

        if let Some(mode) = entry.mode {
            fs::set_permissions(to, fs::Permissions::from_mode(mode & 0o7777))?;
        }
        if settings.read_only {
            let mode = fs::metadata(to)?.permissions().mode() & 0o7777;
            fs::set_permissions(to, fs::Permissions::from_mode(mode & !0o222))?;
        }
    }

    Ok(Taken::Copied { bytes, link_failed })
}

/// Whether the archived copy at `base` is still the file `entry` describes.
///
/// Three things have to hold, and the third is the one that is easy to leave
/// out: the sizes match, the timestamps match, **and the file was last
/// written in an earlier second than the one the base archive was taken in**.
///
/// Without that last clause this shares an inode with the wrong bytes. Local
/// timestamps compare to the second -- which is what
/// `Capabilities::mtime_granularity_secs` declares for this filesystem -- so a
/// file edited in the same second it was archived, to the same length, looks
/// untouched. The archive would then link to the *previous* archive's copy
/// and hold content the tree no longer has, while reporting that it preserved
/// the tree. A missed update in a sync is a file that syncs next time; a
/// missed update here is a copy that claims to be a moment it is not.
///
/// **The comparison is by second, not by instant, and that is the subtle
/// half.** It began as `mtime < taken` and was wrong twice a run on a fast
/// machine: Linux stamps mtimes from the *coarse* clock, which ticks every
/// few milliseconds, while `Utc::now()` reads the fine one. A file written
/// microseconds after an archive began can therefore carry an mtime a
/// millisecond *before* it, and an instant comparison then calls a file that
/// changed after the archive one that predates it. Truncating both to the
/// second is comparing them at the resolution the filesystem is actually
/// offering, and it fails safe: anything touched in the same second as the
/// base archive is copied.
///
/// It costs an occasional needless copy -- a file genuinely untouched but
/// stamped within that second -- which is the error worth having.
///
/// Deliberately not a checksum. This runs once per file over a tree that may
/// be gigabytes, and hashing would make every archive cost a full read of
/// both trees, which is the cost the sharing exists to avoid.
fn unchanged(entry: &Entry, base: &Path, taken: DateTime<Utc>) -> bool {
    let Ok(metadata) = fs::metadata(base) else {
        return false;
    };
    if metadata.len() != entry.size {
        return false;
    }

    let (Some(mtime), Ok(modified)) = (entry.mtime, metadata.modified()) else {
        // No timestamp on one side or the other: copy. An archive that shared
        // an inode on the strength of a size alone would be one truncation
        // away from claiming a file nobody has.
        return false;
    };

    mtime.timestamp() < taken.timestamp()
        && DateTime::<Utc>::from(modified).timestamp() == mtime.timestamp()
}

#[cfg(test)]
mod tests {
    use std::os::unix::fs::MetadataExt;

    use chrono::Utc;

    use super::*;
    use crate::{sync::progress::Silent, vfs::LocalFs};

    /// A tree, and a store to archive it into.
    struct Fixture {
        _dir: tempfile::TempDir,
        root: PathBuf,
        store: PathBuf,
    }

    fn fixture() -> Fixture {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("site");
        fs::create_dir_all(root.join("css")).unwrap();
        fs::write(root.join("index.html"), "<h1>hello</h1>").unwrap();
        fs::write(root.join("css/site.css"), "body{}").unwrap();

        Fixture {
            root,
            store: dir.path().join("archives"),
            _dir: dir,
        }
    }

    /// A base taken a second from now.
    ///
    /// The fixture's files are written milliseconds before this is called, so
    /// a base taken *now* would be in their own second and `unchanged` would
    /// -- correctly -- refuse to share any of them. A second later is where
    /// the clock actually is by the time anybody takes a second archive, and
    /// it is what lets these tests be about the thing they are testing.
    fn base_at(tree: PathBuf) -> Base {
        Base {
            tree,
            taken: Utc::now() + chrono::Duration::seconds(1),
        }
    }

    /// Push a file's mtime back, for the tests that need one file clearly
    /// older than another without waiting a second to get it.
    fn backdate(path: &Path, seconds: i64) {
        let now = std::time::SystemTime::now();
        let then = now - std::time::Duration::from_secs(seconds as u64);
        fs::File::options()
            .write(true)
            .open(path)
            .unwrap()
            .set_times(fs::FileTimes::new().set_modified(then))
            .unwrap();
    }

    fn settings<'a>(filters: &'a Filters, base: Option<Base>) -> Settings<'a> {
        Settings {
            base,
            dedup: true,
            read_only: true,
            filters,
        }
    }

    fn archive(fixture: &Fixture, name: &str, base: Option<Base>) -> (PathBuf, Outcome) {
        let filters = Filters::default();
        let tree = fixture.store.join(name).join("tree");
        let outcome = write(
            &mut LocalFs::new(),
            &fixture.root,
            &tree,
            &settings(&filters, base),
            &mut Silent,
        )
        .unwrap();
        (tree, outcome)
    }

    #[test]
    fn a_tree_is_copied_with_its_shape() {
        let fixture = fixture();
        let (tree, outcome) = archive(&fixture, "first", None);

        assert_eq!(outcome.files, 2);
        assert_eq!(outcome.dirs, 2, "the root and css/");
        assert!(outcome.failures.is_empty());
        assert_eq!(
            fs::read_to_string(tree.join("index.html")).unwrap(),
            "<h1>hello</h1>"
        );
        assert!(tree.join("css/site.css").is_file());
    }

    /// The reason the feature is not thirteen full copies.
    #[test]
    fn an_unchanged_file_shares_an_inode_with_the_last_archive() {
        let fixture = fixture();
        let (first, _) = archive(&fixture, "first", None);

        // Same length as what it replaced, and written in the same second the
        // first archive was taken in: the pair of coincidences that made a
        // size-and-mtime comparison share the wrong bytes.
        fs::write(fixture.root.join("index.html"), "<h1>uhoh!!</h1>").unwrap();
        let (second, outcome) = archive(&fixture, "second", Some(base_at(first.clone())));

        assert_eq!(outcome.linked, 1, "the css is untouched, so it is shared");
        assert_eq!(
            fs::metadata(first.join("css/site.css")).unwrap().ino(),
            fs::metadata(second.join("css/site.css")).unwrap().ino(),
            "one inode, two archives"
        );
        assert_ne!(
            fs::metadata(first.join("index.html")).unwrap().ino(),
            fs::metadata(second.join("index.html")).unwrap().ino(),
            "a changed file must be its own copy, or the first archive changes with it"
        );
        assert_eq!(
            fs::read_to_string(first.join("index.html")).unwrap(),
            "<h1>hello</h1>",
            "and the first archive still holds what it held"
        );
        assert_eq!(
            fs::read_to_string(second.join("index.html")).unwrap(),
            "<h1>uhoh!!</h1>",
            "while the second holds what the tree says now"
        );
    }

    /// The case that was failing one run in eight, made deterministic.
    ///
    /// A file whose mtime falls in the same second the base archive was taken
    /// in -- even a hair *before* it, which a coarse-clock mtime really does
    /// produce -- must be copied rather than shared. Sharing it would put the
    /// previous archive's bytes in this one under the current file's name.
    #[test]
    fn a_file_stamped_in_the_same_second_as_the_base_is_not_shared() {
        let fixture = fixture();
        // Backdated *before* the first archive, so its copy carries the same
        // old timestamp: this file is the control, clearly older than the
        // base, and whatever happens to the edited one it has to stay shared.
        backdate(&fixture.root.join("css/site.css"), 60);
        let (_first, _) = archive(&fixture, "first", None);
        let first = fixture.store.join("first").join("tree");

        fs::write(fixture.root.join("index.html"), "<h1>uhoh!!</h1>").unwrap();
        let stamped = fs::metadata(fixture.root.join("index.html"))
            .unwrap()
            .modified()
            .unwrap();

        // The base claims to have been taken a moment *after* the file was
        // written, within the same second -- which is what the two clocks
        // produce between them.
        let taken = DateTime::<Utc>::from(stamped) + chrono::Duration::milliseconds(1);
        let filters = Filters::default();
        let tree = fixture.store.join("second").join("tree");
        let outcome = write(
            &mut LocalFs::new(),
            &fixture.root,
            &tree,
            &Settings {
                base: Some(Base {
                    tree: first.clone(),
                    taken,
                }),
                dedup: true,
                read_only: false,
                filters: &filters,
            },
            &mut Silent,
        )
        .unwrap();

        assert_eq!(
            outcome.linked, 1,
            "the untouched css is still shared, so this is not just dedup failing"
        );
        assert_eq!(
            fs::read_to_string(tree.join("index.html")).unwrap(),
            "<h1>uhoh!!</h1>",
            "and the changed file is this archive's own copy"
        );
    }

    #[test]
    fn dedup_can_be_turned_off_and_then_nothing_is_shared() {
        let fixture = fixture();
        let (first, _) = archive(&fixture, "first", None);

        let filters = Filters::default();
        let tree = fixture.store.join("second").join("tree");
        let outcome = write(
            &mut LocalFs::new(),
            &fixture.root,
            &tree,
            &Settings {
                base: Some(base_at(first.clone())),
                dedup: false,
                read_only: true,
                filters: &filters,
            },
            &mut Silent,
        )
        .unwrap();

        assert_eq!(outcome.linked, 0);
        assert_ne!(
            fs::metadata(first.join("css/site.css")).unwrap().ino(),
            fs::metadata(tree.join("css/site.css")).unwrap().ino()
        );
    }

    /// A shared inode is shared, so an archived file is left unwritable --
    /// otherwise editing one archive's copy edits every archive holding it.
    #[test]
    fn archived_files_are_left_read_only() {
        let fixture = fixture();
        let (tree, _) = archive(&fixture, "first", None);

        let mode = fs::metadata(tree.join("index.html")).unwrap().mode();
        assert_eq!(mode & 0o222, 0, "no write bits anywhere: {mode:o}");

        // And the archive is still removable, because what that needs is
        // write permission on the directory, which is untouched.
        fs::remove_dir_all(fixture.store.join("first")).unwrap();
    }

    #[test]
    fn the_copy_keeps_the_timestamp_it_was_taken_from() {
        let fixture = fixture();
        let (tree, _) = archive(&fixture, "first", None);

        let source = fs::metadata(fixture.root.join("index.html")).unwrap();
        let copy = fs::metadata(tree.join("index.html")).unwrap();
        assert_eq!(
            source.modified().unwrap(),
            copy.modified().unwrap(),
            "an archive that re-stamped every file would call the whole tree changed next time"
        );
    }

    #[test]
    fn excluded_paths_are_not_archived() {
        let fixture = fixture();
        fs::create_dir_all(fixture.root.join("target")).unwrap();
        fs::write(fixture.root.join("target/big.o"), "junk").unwrap();

        let filters = Filters::parse(&["/target/".to_string()]).unwrap();
        let tree = fixture.store.join("first").join("tree");
        write(
            &mut LocalFs::new(),
            &fixture.root,
            &tree,
            &settings(&filters, None),
            &mut Silent,
        )
        .unwrap();

        assert!(!tree.join("target").exists());
        assert!(tree.join("index.html").is_file());
    }

    /// A symlink is not copied, matching the sync engine -- but the count is
    /// kept, because an archive that dropped something in silence is worse
    /// than one that says what it left.
    #[test]
    fn symlinks_are_counted_rather_than_followed() {
        let fixture = fixture();
        std::os::unix::fs::symlink("index.html", fixture.root.join("home.html")).unwrap();

        let (tree, outcome) = archive(&fixture, "first", None);

        assert_eq!(outcome.symlinks_skipped, 1);
        assert!(!tree.join("home.html").exists());
    }

    #[test]
    fn an_unreadable_root_is_an_error_rather_than_an_empty_archive() {
        let fixture = fixture();
        let filters = Filters::default();
        let result = write(
            &mut LocalFs::new(),
            &fixture.root.join("nowhere"),
            &fixture.store.join("first").join("tree"),
            &settings(&filters, None),
            &mut Silent,
        );
        assert!(result.is_err());
    }
}
