//! Walking two trees and building a [`Plan`].
//!
//! Depth-first, listing both sides of each directory and merging by name. The
//! walk is deliberately tolerant: a directory it cannot read becomes an entry
//! in [`Plan::unreadable`] rather than aborting the whole plan, because a plan
//! covering the readable part of a tree is useful and a *silently* partial one
//! is dangerous. The confirmation window shows that list, so an unreadable
//! directory can never be mistaken for an empty one.
//!
//! Symlinks are not transferred. `Vfs` has no "create a symlink" operation
//! yet, and the two alternatives -- following the link and copying its target
//! as a regular file, or quietly dropping it -- both change the tree in ways
//! the user did not ask for. They appear as skipped rows with a caveat
//! instead, which is visible and honest.

use std::path::{Path, PathBuf};

use super::{
    compare::Comparator,
    filters::Filters,
    plan::{self, Plan, Row},
    progress::{Flow, Progress, Silent, Step},
};
use crate::{
    config::Config,
    vfs::{Entry, EntryKind, Vfs, VfsError},
};

/// One side of a sync: a backend, a root, and a name for the window.
///
/// Grouped rather than passed as three parallel arguments, because a planner
/// taking `(source_fs, source_root, source_label, dest_fs, dest_root,
/// dest_label, ..)` is one transposed pair away from syncing the wrong
/// direction -- and the compiler could not tell you.
pub struct Endpoint<'a> {
    pub fs: &'a mut dyn Vfs,
    pub root: &'a Path,
    /// `local` or `remote`, for the confirmation window's header.
    pub label: String,
}

/// Which way files move, and whether extraneous ones are removed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Direction {
    /// Index of the pane files come from: 0 local, 1 remote.
    pub source: usize,
    /// Whether files present only on the destination are deleted.
    pub delete_extraneous: bool,
}

impl Direction {
    pub const fn dest(self) -> usize {
        1 - self.source
    }
}

/// How deep the walk will go before giving up.
///
/// A guard against a symlink loop on a backend that resolves them server-side,
/// or a filesystem that reports a directory as its own child. Hitting it is
/// recorded in [`Plan::unreadable`] rather than silently truncating.
pub(crate) const MAX_DEPTH: usize = 64;

/// Build a plan for syncing `source_root` onto `dest_root`.
pub fn plan(
    source: Endpoint<'_>,
    dest: Endpoint<'_>,
    direction: Direction,
    config: &Config,
) -> Plan {
    plan_with_filters(
        source,
        dest,
        direction,
        config,
        &Filters::default(),
        None,
        &mut Silent,
    )
}

/// Top-level names a plan is limited to, from the source pane's marks.
///
/// Only the top level: marking a directory means the whole directory, so the
/// restriction applies at depth 0 and nowhere below it. Applying it at every
/// level would turn "sync this folder" into "sync the one file inside it
/// whose name happens to match", which is not what marking a folder means.
pub type Scope = std::collections::HashSet<String>;

/// As [`plan`], with exclude rules and an optional [`Scope`] applied.
pub fn plan_with_filters(
    source: Endpoint<'_>,
    dest: Endpoint<'_>,
    direction: Direction,
    config: &Config,
    filters: &Filters,
    scope: Option<&Scope>,
    progress: &mut dyn Progress,
) -> Plan {
    let Endpoint {
        fs: source,
        root: source_root,
        label: source_label,
    } = source;
    let Endpoint {
        fs: dest,
        root: dest_root,
        label: dest_label,
    } = dest;

    let comparator = Comparator::new(&config.compare, source.capabilities(), dest.capabilities());
    let policy = super::safety::DeletePolicy::from_config(&config.safety);

    let mut built = Plan {
        source_root: source_root.to_path_buf(),
        dest_root: dest_root.to_path_buf(),
        source_label,
        dest_label,
        method: comparator.method(),
        tolerance_secs: comparator.tolerance_secs(),
        scoped_to: scope.map(std::collections::HashSet::len),
        ..Plan::default()
    };

    // Whether the destination can preserve what a transfer implies. Computed
    // once: it is a property of the backend, not of each file, and a row that
    // silently loses its timestamp makes the *next* sync re-copy it.
    let dest_caps = dest.capabilities();
    let mtime_caveat = (!dest_caps.set_mtime && source.capabilities().mtime).then_some(
        "the destination cannot set timestamps, so the next sync will see this as changed",
    );
    let mode_caveat = (!dest_caps.mode && source.capabilities().mode)
        .then_some("the destination has no permission bits");

    let flow = walk(
        source,
        source_root,
        dest,
        dest_root,
        Path::new(""),
        0,
        direction,
        &comparator,
        config,
        &policy,
        filters,
        scope,
        progress,
        &mut built,
    );

    // A cancelled walk produces a plan covering whatever it had reached,
    // which is a plan for part of a tree with no way to tell which part. It
    // is marked rather than returned as-is, because the one thing that must
    // not happen is a confirmation window offering to apply it.
    //
    // A walk that stopped itself -- `aborted` -- is marked the same way and
    // says so separately: the plan is equally partial, and the user needs a
    // different sentence, since they did not ask for this one to stop.
    built.cancelled = flow == Flow::Cancel;

    // Said once, and only where it bites. A plan that writes nothing does not
    // need to be told what the destination cannot preserve, and a window that
    // warns about timestamps above a list of zero transfers is noise standing
    // where a real warning will later go.
    if built.rows.iter().any(Row::writes) {
        built.caveats.extend(mtime_caveat);
        built.caveats.extend(mode_caveat);
    }

    // Said whether or not anything is being written, unlike the two above:
    // these are about the *comparison*, and a plan with no rows is exactly
    // when "nothing to do" needs to be read as "nothing to do, by this rule"
    // -- an empty plan produced by a weaker check than the one configured is
    // the silence worth breaking.
    built.caveats.extend(comparator.checksum_refused());
    if built.unhashed > 0 {
        built.caveats.push(
            "some files could not be read to hash; those rows were compared by size and time",
        );
    }

    built.sort();
    built
}

// The recursive worker genuinely needs all of this threaded through it;
// bundling it into a struct would only move the same fields somewhere else.
#[allow(clippy::too_many_arguments)]
fn walk(
    source: &mut dyn Vfs,
    source_root: &Path,
    dest: &mut dyn Vfs,
    dest_root: &Path,
    relative: &Path,
    depth: usize,
    direction: Direction,
    comparator: &Comparator,
    config: &Config,
    policy: &super::safety::DeletePolicy,
    filters: &Filters,
    scope: Option<&Scope>,
    progress: &mut dyn Progress,
    built: &mut Plan,
) -> Flow {
    if depth > MAX_DEPTH {
        built.unreadable.push((
            relative.to_path_buf(),
            format!("stopped at {MAX_DEPTH} levels deep; a symlink loop?"),
        ));
        return Flow::Continue;
    }

    // Asked before the listings rather than after them. A directory on a
    // remote costs two round trips, and reporting it afterwards means a stop
    // pressed during those is noticed only once they are over -- which is
    // precisely when it stops being wanted.
    if progress.keep_going() == Flow::Cancel {
        return Flow::Cancel;
    }

    let source_dir = source_root.join(relative);
    let dest_dir = dest_root.join(relative);

    let source_entries = match source.list(&source_dir) {
        Ok(entries) => entries,
        Err(e) if e.is_connection_lost() => {
            // Logged as well as reported, because of *where* the report
            // goes: the status line, which is one row, holds one sentence,
            // and is gone by the next keystroke. Diagnosing the last one of
            // these took a second run with the log level raised, which is a
            // poor thing to ask of somebody whose sync just died.
            tracing::warn!("the walk gave up listing {}: {e}", source_dir.display());
            built.aborted = Some(format!("the source connection dropped: {e}"));
            return Flow::Cancel;
        }
        Err(e) => {
            // The source side being unreadable means this subtree cannot be
            // planned at all, so it is recorded and skipped rather than
            // producing rows that would delete the destination's copy.
            built
                .unreadable
                .push((relative.to_path_buf(), format!("source: {e}")));
            return Flow::Continue;
        }
    };

    // A destination directory that does not exist yet is not an error: every
    // source entry under it is simply a creation.
    let dest_entries = match dest.list(&dest_dir) {
        Ok(entries) => entries,
        Err(e) if e.is_not_found() => Vec::new(),

        // **A dropped session ends the walk.** Every call after it fails the
        // same way, so carrying on means asking a dead socket about two
        // hundred more directories -- each one waiting out its own stall
        // timeout with the screen frozen -- and then presenting whatever came
        // back as a plan.
        //
        // The reported shape of that: an FTPS session died part way through,
        // 144 destination listings failed, and because a failed listing used
        // to be treated as an empty directory, every file under those 144
        // became a creation. The window offered to upload 1539 files and 52
        // MB over a tree where five files had changed.
        Err(e) if e.is_connection_lost() => {
            tracing::warn!("the walk gave up listing {}: {e}", dest_dir.display());
            built.aborted = Some(format!("the connection dropped: {e}"));
            return Flow::Cancel;
        }

        // Any other failure is about this directory alone -- permission,
        // a server that will not list one path -- so the walk goes on. The
        // subtree is skipped rather than planned from an empty listing: a
        // listing that failed is not evidence of an empty directory, and
        // treating it as one invents a creation for every file in it.
        Err(e) => {
            built
                .unreadable
                .push((relative.to_path_buf(), format!("destination: {e}")));
            return Flow::Continue;
        }
    };

    // Both listings are done, which on a remote is this directory's whole
    // cost. Reported before the comparison so the spinner moves at the rate
    // the network does.
    if progress.step(Step::Directory(relative)) == Flow::Cancel {
        return Flow::Cancel;
    }

    for entry in &source_entries {
        if progress.step(Step::Entry) == Flow::Cancel {
            return Flow::Cancel;
        }

        if skip_hidden(entry, config) {
            continue;
        }

        // Marks, at the top level only. See [`Scope`].
        if depth == 0 && scope.is_some_and(|names| !names.contains(&entry.name)) {
            continue;
        }

        let child = relative.join(&entry.name);

        // The destination's backup directory is lazysync's own bookkeeping,
        // not content. Syncing it would copy old versions back as if they
        // were real files.
        if super::safety::is_backup_path(policy, &child)
            || super::safety::is_partial_path(&config.transfer.partial_suffix, &child)
        {
            continue;
        }

        // Exclude rules. Applied here rather than after planning, so an
        // excluded directory is never descended into at all -- on a remote
        // that is a saved round trip per level.
        let is_dir = matches!(entry.kind, EntryKind::Dir) || entry.symlink_to_dir;
        if filters.excludes(&child, is_dir) {
            continue;
        }

        // The guard against a listing that somehow names a path outside the
        // root. A backend is not supposed to do this; if one does, writing
        // there would escape the sync root entirely.
        if plan::escapes_root(source_root, &child) {
            built.unreadable.push((
                child,
                "entry name escapes the sync root; refusing to plan it".into(),
            ));
            continue;
        }

        let counterpart = dest_entries.iter().find(|d| d.name == entry.name);

        match (entry.kind, counterpart.map(|d| d.kind)) {
            // Symlinks: visible, and deliberately not transferred.
            (EntryKind::Symlink, _) => {
                built.rows.push(Row {
                    caveat: Some("symlink, not transferred"),
                    ..plan::compare_row(
                        child,
                        entry,
                        counterpart.unwrap_or(entry),
                        super::compare::Reason::SameSizeNoTimestamps,
                        comparator.method(),
                        direction.dest(),
                    )
                });
            }

            // A directory on both sides: nothing to transfer, just recurse.
            (EntryKind::Dir, Some(EntryKind::Dir)) => {
                if walk(
                    source,
                    source_root,
                    dest,
                    dest_root,
                    &child,
                    depth + 1,
                    direction,
                    comparator,
                    config,
                    policy,
                    filters,
                    scope,
                    progress,
                    built,
                ) == Flow::Cancel
                {
                    return Flow::Cancel;
                }
            }

            // A directory that does not exist on the destination: create it,
            // then plan its contents.
            (EntryKind::Dir, None) => {
                built.rows.push(plan::create_row(
                    child.clone(),
                    entry,
                    comparator.method(),
                    direction.dest(),
                ));
                if walk(
                    source,
                    source_root,
                    dest,
                    dest_root,
                    &child,
                    depth + 1,
                    direction,
                    comparator,
                    config,
                    policy,
                    filters,
                    scope,
                    progress,
                    built,
                ) == Flow::Cancel
                {
                    return Flow::Cancel;
                }
            }

            // A directory where the destination has a file, or vice versa.
            // Replacing one with the other is a bigger change than an
            // overwrite, so it is flagged rather than performed quietly.
            (EntryKind::Dir, Some(_)) | (EntryKind::File, Some(EntryKind::Dir)) => {
                built.rows.push(Row {
                    caveat: Some(
                        "type differs: one side is a directory. Not transferred -- remove the \
                         destination by hand if this is what you want",
                    ),
                    included: false,
                    ..plan::compare_row(
                        child,
                        entry,
                        counterpart.unwrap_or(entry),
                        super::compare::Reason::SizeDiffers,
                        comparator.method(),
                        direction.dest(),
                    )
                });
            }

            // The source is a file and the destination is a symlink.
            // Writing through it would modify whatever it points at, which
            // may be outside the sync root entirely, so it is flagged and
            // left alone.
            (EntryKind::File, Some(EntryKind::Symlink)) => {
                built.rows.push(Row {
                    caveat: Some(
                        "the destination is a symlink; writing through it could modify a file \
                         outside the sync root. Not transferred",
                    ),
                    included: false,
                    ..plan::compare_row(
                        child,
                        entry,
                        counterpart.unwrap_or(entry),
                        super::compare::Reason::SizeDiffers,
                        comparator.method(),
                        direction.dest(),
                    )
                });
            }

            // The ordinary cases.
            (EntryKind::File, None) => {
                built.rows.push(plan::create_row(
                    child,
                    entry,
                    comparator.method(),
                    direction.dest(),
                ));
            }
            (EntryKind::File, Some(EntryKind::File)) => {
                let other = counterpart.expect("matched Some above");

                // Read only where the answer is in doubt. A size difference
                // is conclusive on its own, so hashing a pair that differs in
                // length would be paying for an answer already given -- and
                // on a deploy hop the same-size set is a small fraction of
                // the tree.
                //
                // This is also the only place the reading *can* happen: the
                // question it settles is what goes into the plan. The walk is
                // on a worker thread, reports through `progress`, and is
                // cancellable between chunks; `compare()` is called while the
                // window draws, which is why it takes digests rather than
                // computing them.
                let digests = if comparator.hashes() && entry.size == other.size {
                    let source_path = source_dir.join(&entry.name);
                    let dest_path = dest_dir.join(&other.name);

                    match (
                        digest(source, &source_path, progress),
                        digest(dest, &dest_path, progress),
                    ) {
                        (Ok(a), Ok(b)) => Some((a, b)),
                        // Unreadable, or gone between the listing and the
                        // read. The row falls back to the weaker comparison
                        // and the plan says once that some rows did -- rather
                        // than claiming a checksum nobody computed, or
                        // refusing two thousand files over one permission
                        // bit.
                        (a, b) => {
                            for failure in [a, b].into_iter().filter_map(Result::err) {
                                tracing::debug!("not hashed: {failure}");
                            }
                            built.unhashed += 1;
                            None
                        }
                    }
                } else {
                    None
                };

                let reason = comparator.compare(
                    entry,
                    other,
                    digests.as_ref().map(|(a, b)| (a.as_str(), b.as_str())),
                );

                // No caveat here any more. What the backend cannot preserve
                // is the same sentence for every one of these rows, so it is
                // recorded once on the plan -- see `Plan::caveats`.
                built.rows.push(plan::compare_row(
                    child,
                    entry,
                    other,
                    reason,
                    comparator.method(),
                    direction.dest(),
                ));
            }
        }
    }

    // Extraneous entries on the destination. Only in a mirror.
    //
    // No readability guard here any more: a directory whose destination
    // listing failed returns above, so reaching this point means the listing
    // was read. Deleting on the strength of one that failed would remove
    // files for no reason other than a transient error.
    if direction.delete_extraneous {
        for entry in &dest_entries {
            if skip_hidden(entry, config) {
                continue;
            }
            if source_entries.iter().any(|s| s.name == entry.name) {
                continue;
            }

            // A scoped mirror deletes only within what was marked. Without
            // this, marking one file and pressing mirror would plan the
            // deletion of everything else on the destination -- the marks
            // would narrow what is *copied* while leaving what is *removed*
            // at full width, which is the worst possible reading of them.
            if depth == 0 && scope.is_some_and(|names| !names.contains(&entry.name)) {
                continue;
            }

            let child = relative.join(&entry.name);

            // Never delete the backup directory. It exists precisely because
            // deletions should be recoverable, and since it lives inside the
            // destination root the next mirror would otherwise see it as
            // extraneous and remove it -- destroying every backup it holds.
            if super::safety::is_backup_path(policy, &child)
                || super::safety::is_partial_path(&config.transfer.partial_suffix, &child)
            {
                continue;
            }

            // An excluded path is not lazysync's business on either side. A
            // mirror that deleted the destination's `target/` because the
            // source's was filtered out would be deleting files the user
            // explicitly told it to ignore.
            let is_dir = matches!(entry.kind, EntryKind::Dir) || entry.symlink_to_dir;
            if filters.excludes(&child, is_dir) {
                continue;
            }
            built.rows.push(plan::delete_row(
                child,
                entry,
                comparator.method(),
                direction.dest(),
            ));
        }
    }

    Flow::Continue
}

/// Hash a file, a chunk at a time, stopping if the walk is cancelled.
///
/// Chunked rather than read whole: a hash is the one part of planning that
/// can take seconds on a single file, and a walk that could not be stopped
/// inside one would be the frozen application `progress` exists to prevent.
/// The chunk is [`transfer::CHUNK`], which is the size the executor already
/// reads with.
fn digest(fs: &mut dyn Vfs, path: &Path, progress: &mut dyn Progress) -> Result<String, VfsError> {
    use sha2::{Digest, Sha256};

    let mut handle = fs.open_read(path, 0)?;
    let mut hasher = Sha256::new();
    let mut buffer = vec![0u8; super::transfer::CHUNK];

    loop {
        if progress.keep_going() == Flow::Cancel {
            // The walk is ending and the digest is not wanted. Returned as
            // an error rather than a partial hash, which would compare as a
            // difference and put a row in a plan that is about to be thrown
            // away. The walk's own cancel check ends it a moment later; this
            // one only stops the reading.
            return Err(VfsError::Io {
                context: format!("hashing {}", path.display()),
                source: std::io::Error::new(std::io::ErrorKind::Interrupted, "cancelled"),
            });
        }

        let read = handle.read(&mut buffer).map_err(|e| VfsError::Io {
            context: format!("hashing {}", path.display()),
            source: e,
        })?;
        if read == 0 {
            break;
        }
        hasher.update(&buffer[..read]);
    }

    handle.finish()?;
    Ok(format!("{:x}", hasher.finalize()))
}

/// Whether an entry is excluded because dotfiles are hidden.
///
/// Tied to the browser's own `show_hidden` so that what you see is what gets
/// synced. A sync that silently included files the panes were not showing
/// would be a plan you could not review.
fn skip_hidden(entry: &Entry, config: &Config) -> bool {
    !config.show_hidden && entry.is_hidden()
}

/// Re-stat one row's two sides.
///
/// Used before applying, so that a plan built a minute ago is checked against
/// the tree as it is now. Returns the fresh entries, or an error naming what
/// changed.
pub fn recheck(
    source: &mut dyn Vfs,
    source_root: &Path,
    dest: &mut dyn Vfs,
    dest_root: &Path,
    relative: &Path,
) -> Result<(Option<Entry>, Option<Entry>), VfsError> {
    let from = match source.stat(&source_root.join(relative)) {
        Ok(entry) => Some(entry),
        Err(e) if e.is_not_found() => None,
        Err(e) => return Err(e),
    };
    let to = match dest.stat(&dest_root.join(relative)) {
        Ok(entry) => Some(entry),
        Err(e) if e.is_not_found() => None,
        Err(e) => return Err(e),
    };
    Ok((from, to))
}

/// Paths whose destination changed since the plan was built.
pub fn stale_rows(plan: &Plan, checked: &[(PathBuf, Option<Entry>)]) -> Vec<PathBuf> {
    let mut stale = Vec::new();

    for (path, current) in checked {
        let Some(row) = plan.rows.iter().find(|r| r.path == *path) else {
            continue;
        };

        let planned = row.dest;
        let now = current.as_ref().map(super::plan::Side::from_entry);

        if planned != now {
            stale.push(path.clone());
        }
    }

    stale
}

#[cfg(test)]
mod tests {
    use std::fs;

    use filetime::FileTime;
    use tempfile::TempDir;

    use super::*;
    use crate::{
        config::{CompareMethod, Config},
        sync::plan::{Action, Section},
        vfs::LocalFs,
    };

    /// Write `content` to `path`, with a fixed mtime so comparisons are
    /// deterministic rather than depending on how fast the test ran.
    pub(super) fn write(path: &Path, content: &str, epoch: i64) {
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent).unwrap();
        }
        fs::write(path, content).unwrap();
        filetime::set_file_mtime(path, FileTime::from_unix_time(epoch, 0)).unwrap();
    }

    pub(super) struct Trees {
        _dir: TempDir,
        pub(super) left: PathBuf,
        pub(super) right: PathBuf,
    }

    pub(super) fn trees() -> Trees {
        let dir = tempfile::tempdir().unwrap();
        let left = dir.path().join("left");
        let right = dir.path().join("right");
        fs::create_dir_all(&left).unwrap();
        fs::create_dir_all(&right).unwrap();
        Trees {
            _dir: dir,
            left,
            right,
        }
    }

    /// A local filesystem whose listings start failing part way through.
    ///
    /// The shape of the report this exists for: an FTPS session that answered
    /// the first few directories and then stopped answering at all.
    struct Flaky {
        inner: LocalFs,
        /// Listings answered normally before the failures begin.
        healthy: usize,
        listed: usize,
        /// What every listing after that fails with.
        error: fn() -> VfsError,
    }

    impl Flaky {
        fn new(healthy: usize, error: fn() -> VfsError) -> Self {
            Self {
                inner: LocalFs::new(),
                healthy,
                listed: 0,
                error,
            }
        }

        fn dropped_connection() -> VfsError {
            // What the reporter saw, down to the wording: a read that hit its
            // stall timeout, surfaced by `remotefs` as a connection error.
            VfsError::ConnectionLost {
                context: "listing /www/sandbox/fire-starting".into(),
                message: "Connection error: Resource temporarily unavailable".into(),
            }
        }

        fn refused() -> VfsError {
            VfsError::PermissionDenied("/www/sandbox/private".into())
        }
    }

    impl Vfs for Flaky {
        fn list(&mut self, path: &Path) -> Result<Vec<Entry>, VfsError> {
            self.listed += 1;
            if self.listed > self.healthy {
                return Err((self.error)());
            }
            self.inner.list(path)
        }

        fn scheme(&self) -> &str {
            self.inner.scheme()
        }
        fn naming(&self) -> crate::vfs::Naming {
            self.inner.naming()
        }
        fn capabilities(&self) -> crate::vfs::Capabilities {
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
        ) -> Result<Box<dyn crate::vfs::ReadHandle>, VfsError> {
            self.inner.open_read(path, offset)
        }
        fn open_write(
            &mut self,
            path: &Path,
            metadata: &crate::vfs::WriteMetadata,
            append: bool,
        ) -> Result<Box<dyn crate::vfs::WriteHandle>, VfsError> {
            self.inner.open_write(path, metadata, append)
        }
        fn write_from(
            &mut self,
            path: &Path,
            metadata: &crate::vfs::WriteMetadata,
            src: &mut (dyn std::io::Read + Send),
        ) -> Result<u64, VfsError> {
            self.inner.write_from(path, metadata, src)
        }
        fn set_times(
            &mut self,
            path: &Path,
            metadata: &crate::vfs::WriteMetadata,
        ) -> Result<(), VfsError> {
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

    /// Both trees, with a destination that stops answering.
    fn against_flaky(t: &Trees, dest: &mut Flaky) -> Plan {
        let mut source = LocalFs::new();
        plan_with_filters(
            Endpoint {
                fs: &mut source,
                root: &t.left,
                label: "local".into(),
            },
            Endpoint {
                fs: dest,
                root: &t.right,
                label: "remote".into(),
            },
            Direction {
                source: 0,
                delete_extraneous: false,
            },
            &Config::default(),
            &Filters::default(),
            None,
            &mut super::Silent,
        )
    }

    /// A tree that exists identically on both sides, deep enough to walk.
    fn mirrored(t: &Trees) {
        for dir in ["", "one", "two", "three", "three/deep"] {
            for name in ["a.txt", "b.txt"] {
                let relative = Path::new(dir).join(name);
                write(&t.left.join(&relative), "same", 1000);
                write(&t.right.join(&relative), "same", 1000);
            }
        }
    }

    /// **The 1539 creates.** A session that dies part way through a walk must
    /// end it, not have every directory after it answer "empty".
    ///
    /// As reported: an FTPS connection dropped mid-plan, 144 destination
    /// listings failed, and because a failed listing was treated as an empty
    /// directory, every file under those 144 became a creation. The window
    /// offered to upload 1539 files and 52 MB to a tree where five files had
    /// changed -- and a create, unlike an overwrite, carries no destination
    /// side for the executor to re-check before writing.
    #[test]
    fn a_dropped_connection_ends_the_walk_rather_than_inventing_creations() {
        let t = trees();
        mirrored(&t);

        let mut dest = Flaky::new(1, Flaky::dropped_connection);
        let plan = against_flaky(&t, &mut dest);

        assert!(plan.cancelled, "a partial plan must never be offered");
        let why = plan.aborted.expect("and it has to say why");
        assert!(why.contains("connection dropped"), "{why}");

        assert!(
            !plan
                .rows
                .iter()
                .any(|row| matches!(row.action, Action::Create)),
            "a listing that failed is not evidence of an empty directory: {:?}",
            plan.rows
                .iter()
                .filter(|r| matches!(r.action, Action::Create))
                .map(|r| &r.path)
                .collect::<Vec<_>>()
        );
    }

    /// And it stops *immediately*, rather than paying a stall timeout per
    /// remaining directory with the screen frozen.
    #[test]
    fn a_dropped_connection_is_not_asked_again() {
        let t = trees();
        mirrored(&t);

        let mut dest = Flaky::new(1, Flaky::dropped_connection);
        let _ = against_flaky(&t, &mut dest);

        assert_eq!(
            dest.listed, 2,
            "one good listing, one that failed, and no further questions"
        );
    }

    /// A failure that is about one directory is still only about that one:
    /// the walk goes on, and the directory is reported rather than planned
    /// from a listing nobody has.
    #[test]
    fn an_unreadable_directory_is_skipped_not_treated_as_empty() {
        let t = trees();
        mirrored(&t);

        // Healthy enough to list the root, then refuse everything below it.
        let mut dest = Flaky::new(1, Flaky::refused);
        let plan = against_flaky(&t, &mut dest);

        assert!(!plan.cancelled, "one refused directory is not a dead walk");
        assert!(plan.aborted.is_none());
        assert!(
            dest.listed > 2,
            "the walk carries on past a single refusal: {} listings",
            dest.listed
        );
        assert!(
            !plan
                .rows
                .iter()
                .any(|row| matches!(row.action, Action::Create)),
            "nothing may be planned from a listing that failed"
        );
        assert!(
            !plan.unreadable.is_empty(),
            "and what was skipped has to be reported"
        );
    }

    /// Watches a walk, and can stop it after a given number of entries.
    struct Watcher {
        directories: Vec<PathBuf>,
        entries: usize,
        stop_after: Option<usize>,
    }

    impl Watcher {
        fn new(stop_after: Option<usize>) -> Self {
            Self {
                directories: Vec::new(),
                entries: 0,
                stop_after,
            }
        }
    }

    impl Progress for Watcher {
        fn step(&mut self, step: Step<'_>) -> Flow {
            match step {
                Step::Directory(path) => self.directories.push(path.to_path_buf()),
                Step::Entry => self.entries += 1,
            }

            match self.stop_after {
                Some(limit) if self.entries > limit => Flow::Cancel,
                _ => Flow::Continue,
            }
        }
    }

    fn watched(t: &Trees, watcher: &mut dyn Progress) -> Plan {
        let mut source = LocalFs::new();
        let mut dest = LocalFs::new();
        plan_with_filters(
            Endpoint {
                fs: &mut source,
                root: &t.left,
                label: "local".into(),
            },
            Endpoint {
                fs: &mut dest,
                root: &t.right,
                label: "remote".into(),
            },
            Direction {
                source: 0,
                delete_extraneous: false,
            },
            &Config::default(),
            &Filters::default(),
            None,
            watcher,
        )
    }

    /// The walk reports every directory it lists, which is what the spinner
    /// counts and what makes a long scan legible.
    #[test]
    fn the_walk_reports_each_directory_it_lists() {
        let t = trees();
        write(&t.left.join("top.txt"), "a", 1000);
        write(&t.left.join("src/api/handler.rs"), "b", 1000);

        let mut watcher = Watcher::new(None);
        let plan = watched(&t, &mut watcher);

        assert!(!plan.cancelled);
        assert_eq!(
            watcher.directories,
            vec![
                PathBuf::from(""),
                PathBuf::from("src"),
                PathBuf::from("src/api")
            ],
            "the root and every directory below it, depth first"
        );
        assert!(watcher.entries >= 3, "{} entries", watcher.entries);
    }

    /// Stopping the walk abandons the plan rather than returning the part of
    /// it that was built. Half a tree is not a plan, and a window offering to
    /// apply one would be offering to sync a subset nobody chose.
    #[test]
    fn a_cancelled_walk_produces_a_plan_marked_as_such() {
        let t = trees();
        for index in 0..20 {
            write(&t.left.join(format!("file-{index:02}.txt")), "x", 1000);
        }

        let mut watcher = Watcher::new(Some(3));
        let plan = watched(&t, &mut watcher);

        assert!(plan.cancelled, "the walk was stopped");
        assert!(
            plan.rows.len() < 20,
            "it should have stopped early, not run to completion"
        );
    }

    /// And a walk nobody interrupts is never marked cancelled, so the flag
    /// cannot quietly suppress a real plan.
    #[test]
    fn an_uninterrupted_walk_is_not_cancelled() {
        let t = trees();
        write(&t.left.join("one.txt"), "a", 1000);

        let plan = watched(&t, &mut super::Silent);
        assert!(!plan.cancelled);
        assert_eq!(plan.rows.len(), 1);
    }

    fn run(t: &Trees, delete_extraneous: bool, config: &Config) -> Plan {
        let mut source = LocalFs::new();
        let mut dest = LocalFs::new();
        plan(
            Endpoint {
                fs: &mut source,
                root: &t.left,
                label: "local".into(),
            },
            Endpoint {
                fs: &mut dest,
                root: &t.right,
                label: "remote".into(),
            },
            Direction {
                source: 0,
                delete_extraneous,
            },
            config,
        )
    }

    fn paths(plan: &Plan, action: Action) -> Vec<String> {
        let mut found: Vec<String> = plan
            .rows
            .iter()
            .filter(|r| r.action == action)
            .map(|r| r.path.display().to_string())
            .collect();
        found.sort();
        found
    }

    #[test]
    fn a_new_file_is_planned_as_a_create() {
        let t = trees();
        write(&t.left.join("a.txt"), "hello", 1000);

        let plan = run(&t, false, &Config::default());

        assert_eq!(paths(&plan, Action::Create), ["a.txt"]);
        assert_eq!(plan.totals().bytes_out, 5);
        assert!(plan.can_apply());
    }

    #[test]
    fn an_identical_file_is_skipped() {
        let t = trees();
        write(&t.left.join("a.txt"), "hello", 1000);
        write(&t.right.join("a.txt"), "hello", 1000);

        let plan = run(&t, false, &Config::default());

        assert_eq!(plan.count(Section::Skipped), 1);
        assert_eq!(plan.totals().operations(), 0);
        assert!(plan.is_empty(), "nothing to do means nothing to confirm");
    }

    #[test]
    fn a_changed_file_is_an_overwrite_with_both_sides_shown() {
        let t = trees();
        write(&t.left.join("a.txt"), "hello world", 2000);
        write(&t.right.join("a.txt"), "hello", 1000);

        let plan = run(&t, false, &Config::default());
        let row = plan
            .rows
            .iter()
            .find(|r| r.path == Path::new("a.txt"))
            .unwrap();

        assert_eq!(row.action, Action::Overwrite);
        assert_eq!(row.source.unwrap().size, 11);
        assert_eq!(
            row.dest.unwrap().size,
            5,
            "the window needs the destination's size to show what is being replaced"
        );
        assert!(row.source.unwrap().mtime.is_some());
        assert!(row.dest.unwrap().mtime.is_some());
    }

    /// The case the window colours red.
    #[test]
    fn a_newer_destination_is_flagged() {
        let t = trees();
        write(&t.left.join("notes.md"), "aaaaa", 1000);
        write(&t.right.join("notes.md"), "bbbbb", 2000);

        let plan = run(&t, false, &Config::default());
        let row = &plan.rows[0];

        assert_eq!(row.action, Action::Overwrite);
        assert!(
            row.clobbers_newer(),
            "same size but a newer destination still means data loss"
        );
        assert_eq!(plan.totals().clobbers_newer, 1);
    }

    #[test]
    fn extraneous_files_are_only_deleted_in_a_mirror() {
        let t = trees();
        write(&t.left.join("keep"), "x", 1000);
        write(&t.right.join("keep"), "x", 1000);
        write(&t.right.join("extra"), "y", 1000);

        let push = run(&t, false, &Config::default());
        assert_eq!(push.count(Section::Delete), 0, "push must not delete");

        let mirror = run(&t, true, &Config::default());
        assert_eq!(paths(&mirror, Action::Delete), ["extra"]);
        assert_eq!(mirror.totals().bytes_deleted, 1);
    }

    #[test]
    fn nested_directories_are_walked_and_created() {
        let t = trees();
        write(&t.left.join("src/api/handler.rs"), "fn main() {}", 1000);

        let plan = run(&t, false, &Config::default());

        assert_eq!(paths(&plan, Action::Create), ["src/api/handler.rs"]);
        assert_eq!(paths(&plan, Action::CreateDir), ["src", "src/api"]);
        // Paired with the pane each belongs on. A push writes to pane 1, so
        // every directory it needs is created there and none locally.
        assert_eq!(
            plan.required_directories(),
            vec![(1, PathBuf::from("src")), (1, PathBuf::from("src/api"))]
        );
    }

    #[test]
    fn dotfiles_follow_the_browsers_own_setting() {
        let t = trees();
        write(&t.left.join(".env"), "SECRET=1", 1000);
        write(&t.left.join("visible"), "x", 1000);

        let hidden = run(&t, false, &Config::default());
        assert_eq!(
            paths(&hidden, Action::Create),
            ["visible"],
            "a sync must not include files the panes were not showing"
        );

        let shown = run(
            &t,
            false,
            &Config {
                show_hidden: true,
                ..Config::default()
            },
        );
        assert_eq!(paths(&shown, Action::Create), [".env", "visible"]);
    }

    /// A directory facing a file is a bigger change than an overwrite, so it
    /// is excluded by default and labelled.
    #[test]
    fn a_type_mismatch_is_flagged_and_excluded() {
        let t = trees();
        fs::create_dir_all(t.left.join("thing")).unwrap();
        write(&t.left.join("thing/inner"), "x", 1000);
        write(&t.right.join("thing"), "i am a file", 1000);

        let plan = run(&t, false, &Config::default());
        let row = plan
            .rows
            .iter()
            .find(|r| r.path == Path::new("thing"))
            .unwrap();

        assert!(!row.included, "it should not be applied without a decision");
        assert!(row.caveat.unwrap().contains("type differs"));
    }

    #[test]
    fn symlinks_are_shown_but_not_transferred() {
        let t = trees();
        write(&t.left.join("real"), "x", 1000);
        #[cfg(unix)]
        std::os::unix::fs::symlink("real", t.left.join("link")).unwrap();

        let plan = run(&t, false, &Config::default());

        #[cfg(unix)]
        {
            let row = plan
                .rows
                .iter()
                .find(|r| r.path == Path::new("link"))
                .unwrap();
            assert_eq!(row.action, Action::Skip);
            assert!(row.caveat.unwrap().contains("symlink"));
            assert_eq!(row.bytes(), 0);
        }
        assert_eq!(paths(&plan, Action::Create), ["real"]);
    }

    /// An unreadable directory must be reported, never silently treated as
    /// empty -- on a mirror that would plan the deletion of everything in it.
    #[cfg(unix)]
    #[test]
    fn an_unreadable_source_directory_is_reported_not_skipped_silently() {
        use std::os::unix::fs::PermissionsExt;

        let t = trees();
        let locked = t.left.join("locked");
        fs::create_dir_all(&locked).unwrap();
        write(&locked.join("inside"), "x", 1000);
        fs::set_permissions(&locked, fs::Permissions::from_mode(0o000)).unwrap();

        let plan = run(&t, true, &Config::default());

        // Restore before any assertion can fail and leak the mode.
        fs::set_permissions(&locked, fs::Permissions::from_mode(0o755)).unwrap();

        assert!(
            plan.unreadable
                .iter()
                .any(|(p, _)| p == Path::new("locked")),
            "an unreadable directory has to appear in the plan: {:?}",
            plan.unreadable
        );
        // Strictly deeper than `locked`. The directory's own CreateDir row is
        // correct and expected -- it exists on the source, so mirroring its
        // existence is right; only its *contents* are unknown. `starts_with`
        // alone would match that row, since Path compares whole components and
        // "locked" does start with "locked/".
        assert!(
            !plan
                .rows
                .iter()
                .any(|r| r.path.components().count() > 1 && r.path.starts_with("locked")),
            "nothing inside an unreadable directory should be planned: {:?}",
            plan.rows.iter().map(|r| &r.path).collect::<Vec<_>>()
        );
    }

    /// Deletions must never be planned from a destination listing that failed
    /// to read.
    #[cfg(unix)]
    #[test]
    fn deletions_are_suppressed_when_the_destination_cannot_be_listed() {
        use std::os::unix::fs::PermissionsExt;

        let t = trees();
        fs::create_dir_all(t.left.join("d")).unwrap();
        write(&t.left.join("d/keep"), "x", 1000);

        let locked = t.right.join("d");
        fs::create_dir_all(&locked).unwrap();
        write(&locked.join("victim"), "y", 1000);
        fs::set_permissions(&locked, fs::Permissions::from_mode(0o000)).unwrap();

        let plan = run(&t, true, &Config::default());
        fs::set_permissions(&locked, fs::Permissions::from_mode(0o755)).unwrap();

        assert_eq!(
            plan.count(Section::Delete),
            0,
            "a transient read failure must not become a deletion"
        );
        assert!(plan
            .unreadable
            .iter()
            .any(|(_, why)| why.contains("destination")));
    }

    #[test]
    fn the_plan_records_how_it_compared() {
        let t = trees();
        write(&t.left.join("a"), "x", 1000);

        let plan = run(&t, false, &Config::default());
        assert_eq!(plan.method, super::super::compare::Method::SizeMtime);
        assert!(plan.tolerance_secs >= 1);

        let size_only = run(
            &t,
            false,
            &Config {
                compare: crate::config::Compare {
                    method: CompareMethod::SizeOnly,
                    ..Default::default()
                },
                ..Config::default()
            },
        );
        assert_eq!(size_only.method, super::super::compare::Method::SizeOnly);
    }

    /// Timestamps within the tolerance must not produce work, which is the
    /// whole point of having one.
    #[test]
    fn a_one_second_skew_does_not_produce_an_overwrite() {
        let t = trees();
        write(&t.left.join("a"), "hello", 1001);
        write(&t.right.join("a"), "hello", 1000);

        let plan = run(&t, false, &Config::default());
        assert_eq!(
            plan.totals().operations(),
            0,
            "a 1s skew is inside the default 2s tolerance"
        );
    }

    #[test]
    fn an_empty_source_against_a_populated_destination_plans_nothing_without_mirror() {
        let t = trees();
        write(&t.right.join("only-there"), "x", 1000);

        let plan = run(&t, false, &Config::default());
        assert!(plan.is_empty());
        assert_eq!(plan.rows.len(), 0);
    }

    #[test]
    fn rechecking_notices_a_destination_that_changed() {
        let t = trees();
        write(&t.left.join("a"), "hello", 2000);
        write(&t.right.join("a"), "old", 1000);

        let plan = run(&t, false, &Config::default());

        // Someone else writes to the destination after the plan was built.
        write(&t.right.join("a"), "changed underneath", 3000);

        let mut source = LocalFs::new();
        let mut dest = LocalFs::new();
        let (_, now) = recheck(&mut source, &t.left, &mut dest, &t.right, Path::new("a")).unwrap();

        let stale = stale_rows(&plan, &[(PathBuf::from("a"), now)]);
        assert_eq!(
            stale,
            vec![PathBuf::from("a")],
            "applying a plan against a tree that moved under it has to be detectable"
        );
    }

    #[test]
    fn rechecking_an_unchanged_row_reports_nothing_stale() {
        let t = trees();
        write(&t.left.join("a"), "hello", 2000);
        write(&t.right.join("a"), "old", 1000);

        let plan = run(&t, false, &Config::default());

        let mut source = LocalFs::new();
        let mut dest = LocalFs::new();
        let (_, now) = recheck(&mut source, &t.left, &mut dest, &t.right, Path::new("a")).unwrap();

        assert!(stale_rows(&plan, &[(PathBuf::from("a"), now)]).is_empty());
    }

    /// Without this, the second mirror run deletes the backups the first one
    /// made -- destroying exactly the safety net that justifies deleting at
    /// all.
    #[test]
    fn the_backup_directory_is_neither_synced_nor_deleted() {
        let t = trees();
        write(&t.left.join("keep"), "x", 1000);
        write(&t.right.join("keep"), "x", 1000);
        // What a previous mirror run left behind.
        write(
            &t.right.join(".lazysync-backup/old"),
            "a previous version",
            500,
        );

        let plan = run(&t, true, &Config::default());

        assert_eq!(
            plan.count(Section::Delete),
            0,
            "the backup directory must not be planned for deletion: {:?}",
            plan.rows.iter().map(|r| &r.path).collect::<Vec<_>>()
        );
        assert!(
            !plan
                .rows
                .iter()
                .any(|r| r.path.starts_with(".lazysync-backup")),
            "and it must not appear as content either"
        );
    }

    /// With deletions permanent there is no backup directory, so a path of
    /// that name is ordinary content and must be synced.
    ///
    /// `show_hidden` is on and the directory is not dotted, to isolate the
    /// backup-path rule from the dotfile filter -- the default
    /// `.lazysync-backup` is hidden anyway, so a test using it would pass
    /// whatever this rule did.
    #[test]
    fn a_backup_named_path_is_ordinary_content_when_deletions_are_permanent() {
        let t = trees();
        let config = Config {
            show_hidden: true,
            safety: crate::config::Safety {
                backup_dir: String::new(),
                ..Default::default()
            },
            ..Config::default()
        };
        write(&t.left.join("backups/thing"), "mine", 1000);

        let plan = run(&t, false, &config);
        assert!(
            plan.rows
                .iter()
                .any(|r| r.path == Path::new("backups/thing")),
            "{:?}",
            plan.rows.iter().map(|r| &r.path).collect::<Vec<_>>()
        );
    }

    /// And the converse: a *configured* backup directory is excluded even
    /// when it is not hidden and dotfiles are being shown. Without this the
    /// rule would only ever be doing what the dotfile filter already did.
    #[test]
    fn a_non_hidden_backup_directory_is_still_excluded() {
        let t = trees();
        let config = Config {
            show_hidden: true,
            safety: crate::config::Safety {
                backup_dir: "backups".into(),
                ..Default::default()
            },
            ..Config::default()
        };
        write(&t.left.join("keep"), "x", 1000);
        write(&t.right.join("keep"), "x", 1000);
        write(&t.right.join("backups/old"), "a previous version", 500);

        let plan = run(&t, true, &config);

        assert_eq!(plan.count(Section::Delete), 0, "{:?}", plan.rows);
        assert!(!plan.rows.iter().any(|r| r.path.starts_with("backups")));
    }

    fn scoped(t: &Trees, delete_extraneous: bool, names: &[&str]) -> Plan {
        let scope: Scope = names.iter().map(|s| (*s).to_string()).collect();
        let mut source = LocalFs::new();
        let mut dest = LocalFs::new();
        plan_with_filters(
            Endpoint {
                fs: &mut source,
                root: &t.left,
                label: "local".into(),
            },
            Endpoint {
                fs: &mut dest,
                root: &t.right,
                label: "remote".into(),
            },
            Direction {
                source: 0,
                delete_extraneous,
            },
            &Config::default(),
            &Filters::default(),
            Some(&scope),
            &mut Silent,
        )
    }

    /// Marking a file and pressing push has to plan that file and nothing
    /// else. Before this existed the marks were read by the status line and
    /// by nothing else, so a mark narrowed the count on screen and not the
    /// transfer.
    #[test]
    fn a_scope_plans_only_what_was_marked() {
        let t = trees();
        write(&t.left.join("wanted.php"), "new", 2000);
        write(&t.left.join("ignored.php"), "new", 2000);
        write(&t.left.join("also-ignored.php"), "new", 2000);

        let plan = scoped(&t, false, &["wanted.php"]);

        assert_eq!(plan.rows.len(), 1, "{:?}", plan.rows);
        assert_eq!(plan.rows[0].path, Path::new("wanted.php"));
        assert_eq!(plan.scoped_to, Some(1));
    }

    /// Marking a directory means the directory, not "the one file inside it
    /// whose name matches".
    #[test]
    fn a_marked_directory_carries_its_whole_contents() {
        let t = trees();
        write(&t.left.join("site/index.php"), "a", 2000);
        write(&t.left.join("site/deep/style.css"), "b", 2000);
        write(&t.left.join("elsewhere/other.php"), "c", 2000);

        let plan = scoped(&t, false, &["site"]);

        let paths: Vec<_> = plan.rows.iter().map(|r| r.path.clone()).collect();
        assert!(
            paths.contains(&PathBuf::from("site/index.php")),
            "{paths:?}"
        );
        assert!(
            paths.contains(&PathBuf::from("site/deep/style.css")),
            "nested contents of a marked directory are included: {paths:?}"
        );
        assert!(
            !paths.iter().any(|p| p.starts_with("elsewhere")),
            "{paths:?}"
        );
    }

    /// The dangerous half. A scoped mirror must not plan the deletion of
    /// everything that was not marked -- that would read the marks as
    /// narrowing what is copied while leaving what is *removed* at full
    /// width, which is the worst possible interpretation of them.
    #[test]
    fn a_scoped_mirror_only_deletes_inside_the_scope() {
        let t = trees();
        write(&t.left.join("kept.php"), "a", 2000);
        write(&t.right.join("kept.php"), "a", 2000);
        // Extraneous on the destination, and not marked.
        write(&t.right.join("precious.php"), "do not delete", 2000);
        write(&t.right.join("also-precious.php"), "nor this", 2000);

        let plan = scoped(&t, true, &["kept.php"]);

        assert_eq!(
            plan.count(Section::Delete),
            0,
            "an unmarked destination file must not be deleted: {:?}",
            plan.rows
        );
    }

    /// And the same mirror still deletes what *was* marked, or the scope
    /// would have quietly disabled the feature rather than narrowed it.
    #[test]
    fn a_scoped_mirror_still_deletes_what_was_marked() {
        let t = trees();
        write(&t.right.join("gone.php"), "extraneous", 2000);
        write(&t.right.join("untouched.php"), "extraneous", 2000);

        let plan = scoped(&t, true, &["gone.php"]);

        assert_eq!(plan.count(Section::Delete), 1, "{:?}", plan.rows);
        assert_eq!(plan.rows[0].path, Path::new("gone.php"));
    }

    /// No marks means no scope: the whole directory, as before.
    #[test]
    fn no_scope_plans_everything() {
        let t = trees();
        write(&t.left.join("one.php"), "a", 2000);
        write(&t.left.join("two.php"), "b", 2000);

        let plan = run(&t, false, &Config::default());

        assert_eq!(plan.rows.len(), 2);
        assert_eq!(plan.scoped_to, None);
    }

    /// Filters are what make "advanced syncing" mean more than pushing
    /// `target/` to a web server every time.
    #[test]
    fn excluded_paths_are_not_planned() {
        let t = trees();
        write(&t.left.join("src/main.rs"), "code", 1000);
        write(&t.left.join("target/debug/binary"), "huge", 1000);
        write(&t.left.join("notes.log"), "noise", 1000);

        let filters = Filters::parse(&["target/".to_owned(), "*.log".to_owned()]).unwrap();
        let mut source = LocalFs::new();
        let mut dest = LocalFs::new();
        let plan = plan_with_filters(
            Endpoint {
                fs: &mut source,
                root: &t.left,
                label: "local".into(),
            },
            Endpoint {
                fs: &mut dest,
                root: &t.right,
                label: "remote".into(),
            },
            Direction {
                source: 0,
                delete_extraneous: false,
            },
            &Config::default(),
            &filters,
            None,
            &mut Silent,
        );

        let planned: Vec<String> = plan
            .rows
            .iter()
            .map(|r| r.path.display().to_string())
            .collect();

        assert!(planned.contains(&"src/main.rs".to_string()), "{planned:?}");
        assert!(
            !planned.iter().any(|p| p.starts_with("target")),
            "an excluded directory must not be descended into: {planned:?}"
        );
        assert!(!planned.contains(&"notes.log".to_string()), "{planned:?}");
    }

    /// A mirror must not delete the destination's copy of something the user
    /// filtered out -- that would be deleting files they explicitly told it
    /// to ignore.
    #[test]
    fn a_mirror_does_not_delete_excluded_paths_from_the_destination() {
        let t = trees();
        write(&t.left.join("keep"), "x", 1000);
        write(&t.right.join("keep"), "x", 1000);
        write(&t.right.join("target/debug/their-build"), "theirs", 1000);
        write(&t.right.join("their.log"), "theirs", 1000);

        let filters = Filters::parse(&["target/".to_owned(), "*.log".to_owned()]).unwrap();
        let mut source = LocalFs::new();
        let mut dest = LocalFs::new();
        let plan = plan_with_filters(
            Endpoint {
                fs: &mut source,
                root: &t.left,
                label: "local".into(),
            },
            Endpoint {
                fs: &mut dest,
                root: &t.right,
                label: "remote".into(),
            },
            Direction {
                source: 0,
                delete_extraneous: true,
            },
            &Config::default(),
            &filters,
            None,
            &mut Silent,
        );

        assert_eq!(
            plan.count(Section::Delete),
            0,
            "excluded paths are not lazysync's business on either side: {:?}",
            plan.rows
                .iter()
                .filter(|r| r.action == Action::Delete)
                .map(|r| &r.path)
                .collect::<Vec<_>>()
        );
    }

    #[test]
    fn no_filters_plans_everything() {
        let t = trees();
        write(&t.left.join("target/x"), "a", 1000);
        write(&t.left.join("b.log"), "b", 1000);

        let plan = run(&t, false, &Config::default());
        assert!(plan.rows.iter().any(|r| r.path.starts_with("target")));
        assert!(plan.rows.iter().any(|r| r.path == Path::new("b.log")));
    }

    #[test]
    fn direction_flips_the_destination() {
        assert_eq!(
            Direction {
                source: 0,
                delete_extraneous: false
            }
            .dest(),
            1
        );
        assert_eq!(
            Direction {
                source: 1,
                delete_extraneous: false
            }
            .dest(),
            0
        );
    }
}

#[cfg(test)]
mod checksums {
    use std::{fs, path::Path};

    use filetime::FileTime;

    use super::{
        tests::{trees, write},
        *,
    };
    use crate::{
        config::{CompareMethod, Config},
        sync::compare::{Method, Reason},
        vfs::LocalFs,
    };

    fn config(method: CompareMethod) -> Config {
        let mut config = Config::default();
        config.compare.method = method;
        config
    }

    fn plan_both(left: &Path, right: &Path, config: &Config) -> Plan {
        let mut source = LocalFs::new();
        let mut dest = LocalFs::new();
        plan(
            Endpoint {
                fs: &mut source,
                root: left,
                label: "local".into(),
            },
            Endpoint {
                fs: &mut dest,
                root: right,
                label: "remote".into(),
            },
            Direction {
                source: 0,
                delete_extraneous: false,
            },
            config,
        )
    }

    /// The reported bug, as a fixture.
    ///
    /// Two trees maintained independently have no shared timeline, so an
    /// mtime compared *between* them is not evidence. A same-size edit whose
    /// timestamps land in the same second is judged identical by
    /// `size+mtime` and silently left out of the plan -- which is what
    /// omitted two genuinely changed files from a deploy preview.
    #[test]
    fn a_same_size_same_second_edit_is_found_by_checksum_and_missed_without_it() {
        let t = trees();
        // Same length, same second, different content.
        write(&t.left.join("index.php"), "<?php $a = 1; ?>", 1_700_000_000);
        write(
            &t.right.join("index.php"),
            "<?php $a = 2; ?>",
            1_700_000_000,
        );

        let missed = plan_both(&t.left, &t.right, &config(CompareMethod::SizeMtime));
        assert!(
            missed.rows.iter().all(|row| !row.writes()),
            "the bug being closed: size+mtime sees nothing to do"
        );

        let found = plan_both(&t.left, &t.right, &config(CompareMethod::Checksum));
        assert_eq!(found.method, Method::Checksum, "{:?}", found.caveats);

        let row = found
            .rows
            .iter()
            .find(|row| row.path == Path::new("index.php"))
            .expect("the changed file is in the plan");
        assert_eq!(row.reason, Reason::ChecksumDiffers);
        assert!(row.writes(), "and it would be transferred");
    }

    /// The other direction, which is what stops checksum being a worse
    /// default: identical content with unrelated timestamps is *not* copied.
    #[test]
    fn identical_content_with_different_timestamps_is_left_alone() {
        let t = trees();
        write(&t.left.join("style.css"), "body{}", 1_700_000_000);
        write(&t.right.join("style.css"), "body{}", 1_600_000_000);

        let plan = plan_both(&t.left, &t.right, &config(CompareMethod::Checksum));

        let row = plan
            .rows
            .iter()
            .find(|row| row.path == Path::new("style.css"))
            .expect("the file is in the plan as a skipped row");
        assert_eq!(row.reason, Reason::ChecksumMatches);
        assert!(
            !row.writes(),
            "a year of clock difference is not a difference in the file"
        );
    }

    /// Hashing is only worth it where size cannot answer, so a pair of
    /// different lengths is never read.
    #[test]
    fn files_of_different_sizes_are_not_hashed() {
        let t = trees();
        write(&t.left.join("a.txt"), "longer content", 1_700_000_000);
        write(&t.right.join("a.txt"), "short", 1_700_000_000);

        // Unreadable, so any attempt to hash it would fail and be counted.
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            fs::set_permissions(t.left.join("a.txt"), fs::Permissions::from_mode(0o000)).unwrap();
        }

        let plan = plan_both(&t.left, &t.right, &config(CompareMethod::Checksum));

        assert_eq!(plan.unhashed, 0, "a size difference is already conclusive");
        let row = plan
            .rows
            .iter()
            .find(|row| row.path == Path::new("a.txt"))
            .expect("the row is there");
        assert_eq!(row.reason, Reason::SizeDiffers);
    }

    /// A file that cannot be read degrades its own row and says so once,
    /// rather than claiming a checksum or refusing the whole plan.
    #[cfg(unix)]
    #[test]
    fn an_unreadable_file_degrades_its_row_and_is_counted() {
        use std::os::unix::fs::PermissionsExt;

        let t = trees();
        write(
            &t.left.join("secret.php"),
            "<?php $a = 1; ?>",
            1_700_000_000,
        );
        write(
            &t.right.join("secret.php"),
            "<?php $a = 2; ?>",
            1_700_000_000,
        );
        write(&t.left.join("plain.php"), "one", 1_700_000_000);
        write(&t.right.join("plain.php"), "two", 1_700_000_000);
        fs::set_permissions(t.left.join("secret.php"), fs::Permissions::from_mode(0o000)).unwrap();

        let plan = plan_both(&t.left, &t.right, &config(CompareMethod::Checksum));

        assert_eq!(plan.unhashed, 1);
        assert!(
            plan.caveats
                .iter()
                .any(|c| c.contains("could not be read to hash")),
            "the weaker check has to be admitted: {:?}",
            plan.caveats
        );

        // The row is still there, compared the only way left.
        let row = plan
            .rows
            .iter()
            .find(|row| row.path == Path::new("secret.php"))
            .expect("nothing disappears");
        assert_eq!(row.reason, Reason::SameSizeAndTime);

        // And the readable pair is still compared properly.
        let other = plan
            .rows
            .iter()
            .find(|row| row.path == Path::new("plain.php"))
            .expect("the other file is unaffected");
        assert_eq!(other.reason, Reason::ChecksumDiffers);
    }

    /// Size and mtime stay the default: nothing is read unless asked for.
    #[test]
    fn the_default_plan_hashes_nothing() {
        let t = trees();
        write(&t.left.join("a.txt"), "same", 1_700_000_000);
        write(&t.right.join("a.txt"), "same", 1_700_000_000);

        let plan = plan_both(&t.left, &t.right, &Config::default());

        assert_eq!(plan.method, Method::SizeMtime);
        assert!(plan.caveats.is_empty(), "{:?}", plan.caveats);
        let _ = FileTime::from_unix_time(0, 0);
    }
}
