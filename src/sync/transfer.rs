//! The transfer queue.
//!
//! Phase 3's executor ran a whole plan in one blocking call: no progress, no
//! cancel, and every file read into memory. This replaces it with a state
//! machine the main loop drives a slice at a time -- [`Transfer::step`] copies
//! one chunk and returns -- so between chunks the UI can draw a progress bar
//! and read the keyboard.
//!
//! **Why not a worker thread.** The obvious design is a background thread
//! owning the two backends. It cannot work here without a second connection:
//! the panes own the `Vfs` values, and `Vfs` is `Send` but not `Sync`, so
//! handing them to a thread means the browser loses them for the duration --
//! and an SFTP session cannot be cloned to make a second one without asking
//! for the password again. Stepping cooperatively gives the two things that
//! actually matter, progress and cancellation, with no shared state at all.
//! Parallel transfers within one SSH session would need multiple channels and
//! are a separate piece of work.

use std::{
    collections::VecDeque,
    path::{Path, PathBuf},
    time::{Duration, Instant},
};

use super::{
    executor::{Applied, Outcome, Report},
    plan::{Action, Plan, Resolution, Row, Side},
    safety::DeletePolicy,
};
use crate::vfs::{ReadHandle, Vfs, WriteHandle, WriteMetadata};

/// Point a row's source and destination at the right panes.
///
/// Returns `(source, source_root, dest, dest_root)` for a row whose
/// `target_pane` is `target`. The whole purpose of taking both panes through
/// [`Transfer::step`] is that this decision is per row.
fn split<'a>(
    target: usize,
    local: &'a mut dyn Vfs,
    local_root: &'a Path,
    remote: &'a mut dyn Vfs,
    remote_root: &'a Path,
) -> (&'a mut dyn Vfs, &'a Path, &'a mut dyn Vfs, &'a Path) {
    if target == 0 {
        // Writing locally, so the remote is the source.
        (remote, remote_root, local, local_root)
    } else {
        (local, local_root, remote, remote_root)
    }
}

/// Which pane a row writes to, accounting for a conflict's resolution.
///
/// A conflict row's `target_pane` is a placeholder until it is resolved -- the
/// resolution is what decides. Keeping that mapping in one function is what
/// stops the queue, the totals and the executor from disagreeing about which
/// direction a conflict goes, which would be a silent wrong-way overwrite.
pub fn written_pane(row: &Row) -> usize {
    effective_target_pane(row)
}

fn effective_target_pane(row: &Row) -> usize {
    match row.resolution.and_then(Resolution::target_pane) {
        Some(pane) => pane,
        None => row.target_pane,
    }
}

/// How a plan is to be applied.
///
/// Grouped rather than passed as four more parameters. Partly because the
/// alternative was an eight-argument `apply`, but mostly because these belong
/// together: they are the policy decisions about *how* to write, read straight
/// off the config, and every caller needs all of them. Phase 7's bandwidth cap
/// goes here too rather than widening every signature again.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Settings {
    /// Where deleted files go.
    pub policy: DeletePolicy,
    /// Suffix for the in-progress file, renamed into place when complete.
    pub partial_suffix: String,
    /// Suffix for the file displaced by a conflict resolved "keep both".
    /// Empty means keep-both behaves as keep-local.
    pub conflict_suffix: String,
    /// Whether to pick up a partial file left by an earlier run.
    pub resume: bool,
}

impl Settings {
    /// Read the settings out of the config.
    pub fn from_config(config: &crate::config::Config) -> Self {
        Self {
            policy: DeletePolicy::from_config(&config.safety),
            partial_suffix: config.transfer.partial_suffix.clone(),
            conflict_suffix: config.safety.conflict_suffix.clone(),
            resume: config.transfer.resume,
        }
    }

    /// Settings for a one-off run that must not leave anything behind.
    ///
    /// Used by the headless path and by tests, where a partial file left by a
    /// failure would be a surprise rather than a feature.
    pub fn transient(policy: DeletePolicy) -> Self {
        Self {
            policy,
            partial_suffix: ".lazysync-part".into(),
            conflict_suffix: ".lazysync-conflict".into(),
            resume: false,
        }
    }
}

/// How much is copied per [`Transfer::step`].
///
/// The trade is responsiveness against throughput. 256 KiB over a fast local
/// disk is a fraction of a millisecond and over SFTP is a handful; either way
/// the UI redraws often enough to feel live, and the per-chunk overhead stays
/// invisible next to the transfer itself.
pub const CHUNK: usize = 256 * 1024;

/// What the queue is doing.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum State {
    Running,
    /// Paused between chunks. The current file's streams stay open, so
    /// resuming does not re-send what has already gone.
    Paused,
    /// Cancelled. The file in flight is abandoned and its partial file
    /// removed; files already finished stay finished.
    Cancelling,
    Finished,
}

/// Progress for the file currently being copied.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Current {
    pub path: PathBuf,
    pub done: u64,
    pub total: u64,
}

impl Current {
    pub fn fraction(&self) -> f64 {
        if self.total == 0 {
            // A zero-length file is complete the moment it is created;
            // reporting 0% would leave the bar stuck.
            return 1.0;
        }
        (self.done as f64 / self.total as f64).clamp(0.0, 1.0)
    }
}

/// The file in flight, with its open streams.
struct Active {
    row_index: usize,
    path: PathBuf,
    /// The final absolute path on the side being written.
    ///
    /// Resolved once, when the transfer starts, and never recomputed. It used
    /// to be derived from `plan.dest_root` at completion time -- a single
    /// plan-wide root, which is wrong the moment a plan has rows going both
    /// ways: a bisync row writing locally had its partial file written to the
    /// local root and then renamed onto the *remote* one, so the file appeared
    /// to transfer while landing on the wrong side.
    to: PathBuf,
    /// Where the bytes are being written before the rename.
    partial: PathBuf,
    source: Box<dyn ReadHandle>,
    dest: Option<Box<dyn WriteHandle>>,
    metadata: WriteMetadata,
    done: u64,
    total: u64,
    /// Bytes already present when a partial file was resumed.
    resumed_from: u64,
}

impl Active {
    /// How much of this file has gone, for the aggregate bar.
    fn fraction(&self) -> f64 {
        if self.total == 0 {
            // A zero-length file is complete the moment it is created.
            return 1.0;
        }
        (self.done as f64 / self.total as f64).clamp(0.0, 1.0)
    }
}

/// A plan being applied.
pub struct Transfer {
    plan: Plan,
    /// Indices into `plan.rows`, in the order they will be applied.
    queue: VecDeque<usize>,
    active: Option<Active>,

    state: State,
    report: Report,

    settings: Settings,

    /// Total bytes the plan expects to move, for the aggregate bar.
    total_bytes: u64,
    bytes_done: u64,

    started: Instant,
    /// Bytes at the last throughput sample, and when it was taken.
    sample: (Instant, u64),
    rate_bytes_per_sec: f64,

    /// Directories still to create, shallowest first, each with the pane it
    /// belongs on -- bisync can need a parent directory on either side.
    directories: VecDeque<(usize, PathBuf)>,

    /// An external tool moving the bytes, if one was chosen. Stepped before
    /// the native queue, and dropped once it exits.
    delegated: Option<super::delegate::Delegated>,

    /// How many rows the run began with, for the aggregate bar.
    ///
    /// Taken once, at the start: the queue drains as it goes, so it cannot
    /// answer this later, and a denominator that shrinks with the numerator
    /// is a bar that never moves.
    planned_rows: usize,

    /// Rows dropped because the session died before they were reached.
    ///
    /// Counted rather than recorded one by one: nothing was attempted, so
    /// there is nothing to say about any of them individually, and a hundred
    /// and fifty identical lines is how the report that prompted this buried
    /// its own point. See [`Transfer::abandon_the_rest`].
    not_attempted: usize,
}

impl Transfer {
    /// Queue a plan's included rows for the native engine.
    pub fn new(plan: Plan, settings: Settings) -> Self {
        Self::build(plan, settings, None)
    }

    /// Hand the transfers to an external tool, keeping the rest native.
    ///
    /// The tool gets the creates and overwrites; the deletions stay here. Not
    /// a limitation of the plumbing but a deliberate split: `rsync --delete`
    /// re-derives what is extraneous from the trees as it finds them, which is
    /// precisely the judgement the plan already made and the user already
    /// reviewed, and neither tool has an equivalent of the backup-directory
    /// policy. Delegating the bytes keeps the delete semantics -- and
    /// `safety`'s refusals -- exactly as they are for a native run.
    ///
    /// Spawning is the one thing that can fail here, so the caller can fall
    /// back to [`Transfer::new`] on an error rather than losing the run.
    pub fn delegated(
        plan: Plan,
        settings: Settings,
        tool: super::delegate::Tool,
        endpoints: &super::delegate::Endpoints,
        extra_args: &[String],
    ) -> std::io::Result<Self> {
        let running = super::delegate::Delegated::start(tool, &plan, endpoints, extra_args)?;
        Ok(Self::build(plan, settings, Some(running)))
    }

    fn build(
        plan: Plan,
        settings: Settings,
        delegated: Option<super::delegate::Delegated>,
    ) -> Self {
        // Transfers first, deletions last. A mirror that deletes before it
        // writes leaves the destination briefly missing files that the sync
        // was going to provide -- and if it is interrupted in between, missing
        // them for good.
        let mut transfers = Vec::new();
        let mut deletions = Vec::new();
        for (index, row) in plan.rows.iter().enumerate() {
            if !row.included {
                continue;
            }
            match row.action {
                Action::Create | Action::Overwrite => transfers.push(index),
                Action::Delete => deletions.push(index),
                Action::CreateDir | Action::Skip => {}
                // A conflict is queued only once it has a resolution that
                // moves something. An undecided one never reaches here --
                // `Plan::can_apply` refuses the whole plan first -- but
                // queueing it would be the dangerous reading, so this is
                // explicit rather than a catch-all.
                Action::Conflict => {
                    if row.is_effective() {
                        transfers.push(index);
                    }
                }
            }
        }

        // An external tool is moving these, so the native queue must not move
        // them as well -- that would copy every file twice, the second time
        // over the tool's own output.
        if delegated.is_some() {
            transfers.clear();
        }

        let total_bytes = transfers
            .iter()
            .filter_map(|i| plan.rows.get(*i))
            .map(Row::bytes)
            .fold(0u64, u64::saturating_add);

        let directories: VecDeque<(usize, PathBuf)> = plan.required_directories().into();

        let queue: VecDeque<usize> = transfers.into_iter().chain(deletions).collect();
        let now = Instant::now();

        // Taken before the queue is handed over, because the queue drains as
        // it goes: a denominator that shrinks with the numerator is a bar
        // that never moves.
        let planned_rows = queue.len() + directories.len();

        Self {
            state: if queue.is_empty()
                && plan.required_directories().is_empty()
                && delegated.is_none()
            {
                State::Finished
            } else {
                State::Running
            },
            delegated,
            plan,
            queue,
            active: None,
            not_attempted: 0,
            report: Report::default(),
            settings,
            total_bytes,
            bytes_done: 0,
            started: now,
            sample: (now, 0),
            rate_bytes_per_sec: 0.0,
            planned_rows,
            directories,
        }
    }

    pub const fn state(&self) -> State {
        self.state
    }

    pub const fn is_finished(&self) -> bool {
        matches!(self.state, State::Finished)
    }

    pub const fn report(&self) -> &Report {
        &self.report
    }

    /// The plan being applied.
    ///
    /// Also how a bisync gets its plan back after applying: the queue takes
    /// ownership, so reading it from here keeps exactly one copy. A second
    /// copy kept alongside could drift from what was applied, and the
    /// snapshot would then record agreement for a row that was excluded.
    pub const fn plan(&self) -> &Plan {
        &self.plan
    }

    /// The file being copied, if any.
    pub fn current(&self) -> Option<Current> {
        self.active.as_ref().map(|a| Current {
            path: a.path.clone(),
            done: a.done,
            total: a.total,
        })
    }

    /// The most recent row the run finished, for the rows that have no
    /// in-flight state of their own.
    ///
    /// A deletion is done or not done -- there is nothing to show a bar for,
    /// and nothing sets `current`. So a mirror removing a hundred and fifty
    /// files showed `(between files)` and an empty bar for the whole run,
    /// which is a screen with no evidence on it that anything was happening.
    /// What it can show is the last one that went.
    pub fn last_done(&self) -> Option<(Action, &Path)> {
        let applied = self.report.applied.last()?;
        Some((applied.action, applied.path.as_path()))
    }

    /// How far through the whole plan, by rows, counting the one in flight
    /// for however much of it has gone.
    ///
    /// **Not by bytes.** Bytes are the right measure inside a file and the
    /// wrong one for a plan: a mirror that deletes a hundred and fifty files
    /// moves none, so the bar sat at `0% of the plan` through the entire run
    /// and jumped to 100% when it ended. The one number it could have shown
    /// -- how many of the hundred and fifty were done -- was right there.
    ///
    /// Rows alone would be as bad the other way: a plan of one large file
    /// would sit at 0% until it finished. So the row in flight contributes
    /// its own fraction, which is bytes for a transfer and nothing for a
    /// deletion -- a deletion is done or not done, and it is not in flight
    /// long enough to show.
    pub fn fraction(&self) -> f64 {
        if self.planned_rows == 0 {
            return if self.is_finished() { 1.0 } else { 0.0 };
        }

        let done = self.rows_done() as f64 + self.active.as_ref().map_or(0.0, Active::fraction);
        (done / self.planned_rows as f64).clamp(0.0, 1.0)
    }

    /// Rows finished, derived rather than counted.
    ///
    /// Everything left to do is in one of the three places the queue draws
    /// from, so what is done is what is not in them. Keeping a tally instead
    /// would mean incrementing it at a dozen call sites, one of which would
    /// eventually be missed.
    pub fn rows_done(&self) -> usize {
        let left = self.queue.len() + self.directories.len() + usize::from(self.active.is_some());
        self.planned_rows.saturating_sub(left)
    }

    /// How many rows the run started with.
    pub const fn planned_rows(&self) -> usize {
        self.planned_rows
    }

    pub const fn bytes_done(&self) -> u64 {
        self.bytes_done
    }

    pub const fn total_bytes(&self) -> u64 {
        self.total_bytes
    }

    pub fn elapsed(&self) -> Duration {
        self.started.elapsed()
    }

    /// Bytes per second, smoothed.
    pub const fn rate(&self) -> f64 {
        self.rate_bytes_per_sec
    }

    /// How many files are left, including the one in flight.
    pub fn remaining_files(&self) -> usize {
        self.queue.len() + usize::from(self.active.is_some())
    }

    /// Estimated time remaining.
    ///
    /// `None` until there is a rate to extrapolate from. A made-up ETA in the
    /// first second is worse than none: it is always wrong and people watch it.
    pub fn eta(&self) -> Option<Duration> {
        if self.rate_bytes_per_sec <= 0.0 || self.is_finished() {
            return None;
        }
        let left = self.total_bytes.saturating_sub(self.bytes_done);
        if left == 0 {
            return None;
        }
        Some(Duration::from_secs_f64(
            left as f64 / self.rate_bytes_per_sec,
        ))
    }

    pub fn pause(&mut self) {
        if matches!(self.state, State::Running) {
            self.state = State::Paused;
        }
    }

    pub fn resume(&mut self) {
        if matches!(self.state, State::Paused) {
            self.state = State::Running;
        }
    }

    pub fn toggle_pause(&mut self) {
        match self.state {
            State::Running => self.pause(),
            State::Paused => self.resume(),
            _ => {}
        }
    }

    /// Stop after abandoning the file in flight.
    pub fn cancel(&mut self) {
        if !matches!(self.state, State::Finished) {
            self.state = State::Cancelling;
        }
    }

    /// Do a slice of work. Returns `true` when there is nothing left.
    ///
    /// Takes the backends on each call rather than owning them, so the panes
    /// keep theirs and the browser stays usable the moment the transfer ends.
    /// Copy one chunk, or start or finish one row.
    ///
    /// Takes **both** panes rather than a source and a destination, because a
    /// bisync plan moves files in both directions and each row names the side
    /// it writes to. A one-directional plan simply has every row agree.
    pub fn step(
        &mut self,
        local: &mut dyn Vfs,
        local_root: &Path,
        remote: &mut dyn Vfs,
        remote_root: &Path,
    ) -> bool {
        match self.state {
            State::Finished => return true,
            State::Paused => return false,
            State::Cancelling => {
                // Kill an external tool first: it has its own connection and
                // would keep writing after the UI said stop.
                if let Some(tool) = &mut self.delegated {
                    tool.cancel();
                }
                // The partial file to clean up is on whichever side the active
                // row was writing to.
                if let Some(pane) = self.active_target_pane() {
                    let (_, _, dest, _) = split(pane, local, local_root, remote, remote_root);
                    self.abandon_active(dest);
                }
                self.finish();
                return true;
            }
            State::Running => {}
        }

        // An external tool runs to completion before anything native starts:
        // the deletions come after the writes, exactly as in a native run, so
        // that an interrupted sync never leaves the destination missing a file
        // the sync was about to provide.
        // It finishing falls through, so the same call also starts on the
        // deletions rather than costing an extra frame.
        if self.delegated.is_some() && !self.step_delegated() {
            return false;
        }

        // Directories first, shallowest to deepest, so no create can fail for
        // a missing parent.
        if let Some((pane, relative)) = self.directories.pop_front() {
            let (_, _, dest, dest_root) = split(pane, local, local_root, remote, remote_root);
            let target = dest_root.join(&relative);
            if let Err(e) = dest.create_dir(&target) {
                let outcome = Outcome::from_error(&e, "");
                let dropped = outcome.ends_the_run();
                self.report.applied.push(Applied {
                    path: relative,
                    action: Action::CreateDir,
                    outcome,
                });
                if dropped {
                    self.abandon_the_rest();
                    return true;
                }
            }
            return false;
        }

        if let Some(pane) = self.active_target_pane() {
            let (_, _, dest, _) = split(pane, local, local_root, remote, remote_root);
            self.copy_chunk(dest);
            return false;
        }

        let Some(index) = self.queue.pop_front() else {
            self.finish();
            return true;
        };

        let row = self.plan.rows[index].clone();

        // A resolved conflict is performed as the write its resolution names.
        // `effective_target_pane` is the single place that mapping happens, so
        // the queue, the totals and the executor cannot disagree about which
        // way a conflict goes.
        let target_pane = effective_target_pane(&row);
        let (source, source_root, dest, dest_root) =
            split(target_pane, local, local_root, remote, remote_root);

        match row.action {
            Action::Delete => {
                let outcome = super::executor::delete(dest, dest_root, &row, &self.settings.policy);
                let dropped = outcome.ends_the_run();
                self.report.applied.push(Applied {
                    path: row.path.clone(),
                    action: row.action,
                    outcome,
                });
                if dropped {
                    self.abandon_the_rest();
                    return true;
                }
            }
            Action::Create | Action::Overwrite | Action::Conflict => {
                if let Err(outcome) =
                    self.begin_file(index, &row, source, source_root, dest, dest_root)
                {
                    let dropped = outcome.ends_the_run();
                    self.report.applied.push(Applied {
                        path: row.path.clone(),
                        action: row.action,
                        outcome,
                    });
                    if dropped {
                        self.abandon_the_rest();
                        return true;
                    }
                }
            }
            Action::CreateDir | Action::Skip => {}
        }

        false
    }

    /// Stop: the session is gone, so every row left would fail the same way.
    ///
    /// **The rows not attempted are not failures**, and recording them as
    /// such is what produced the report this exists for: a mirror whose FTPS
    /// session died at the first `stat` ground through a hundred and fifty
    /// deletions in eight seconds and said `150 failed`, which is a statement
    /// about a hundred and fifty files when the fact was one dead socket. It
    /// also buries whichever of them, if any, failed on its own merits.
    ///
    /// They are left out of the report entirely rather than marked up: a row
    /// nobody tried has nothing to say about itself, and the run-level
    /// message says how many there were. Running again once the connection is
    /// back is the way to finish them, which is also what makes stopping
    /// cheap -- nothing is lost that a second run does not redo.
    fn abandon_the_rest(&mut self) {
        self.not_attempted = self.queue.len() + self.directories.len();
        self.directories.clear();
        self.finish();
    }

    /// Drive the external tool. `true` once it has exited and been recorded.
    ///
    /// Each delegated path gets a [`Applied`] entry, so the report reads the
    /// same whether the bytes moved natively or not -- the progress screen and
    /// the audit log both consume it without knowing which happened.
    ///
    /// The tool reports success or failure for the *run*, not per file, so a
    /// failure marks every delegated path as failed. That over-reports: some
    /// of them did transfer. It is the honest direction to err in, because the
    /// alternative is claiming a file reached the far end when the only
    /// evidence says the tool did not finish.
    fn step_delegated(&mut self) -> bool {
        let Some(tool) = &mut self.delegated else {
            return true;
        };

        if !tool.step() {
            return false;
        }

        let label = tool.tool().label();
        let paths: Vec<PathBuf> = tool.paths().to_vec();
        let outcome = tool.outcome();
        self.delegated = None;

        // Credit the planned size of each row: on success that is what
        // crossed the wire, and the tool's own totals cover the whole run
        // rather than per file.
        let planned: Vec<(PathBuf, Action, u64)> = paths
            .iter()
            .filter_map(|path| {
                self.plan
                    .rows
                    .iter()
                    .find(|row| &row.path == path)
                    .map(|row| (path.clone(), row.action, row.bytes()))
            })
            .collect();

        match outcome {
            Ok(()) => {
                for (path, action, bytes) in planned {
                    self.bytes_done = self.bytes_done.saturating_add(bytes);
                    self.report.bytes = self.report.bytes.saturating_add(bytes);
                    self.report.applied.push(Applied {
                        path,
                        action,
                        outcome: Outcome::Transferred { bytes },
                    });
                }
                tracing::info!("{label} finished {} file(s)", self.report.applied.len());
            }
            Err(why) => {
                for (path, action, _) in planned {
                    self.report.applied.push(Applied {
                        path,
                        action,
                        outcome: Outcome::Failed { why: why.clone() },
                    });
                }
                tracing::warn!("{label} failed: {why}");
            }
        }

        true
    }

    /// What the external tool last said, for the progress screen.
    pub fn delegated_progress(&self) -> Option<(&'static str, Option<&str>)> {
        self.delegated
            .as_ref()
            .map(|tool| (tool.tool().label(), tool.progress()))
    }

    /// The pane the in-flight row is writing to, if there is one.
    fn active_target_pane(&self) -> Option<usize> {
        let active = self.active.as_ref()?;
        let row = self.plan.rows.get(active.row_index)?;
        Some(effective_target_pane(row))
    }

    /// Open both streams for one row.
    fn begin_file(
        &mut self,
        index: usize,
        row: &Row,
        source: &mut dyn Vfs,
        source_root: &Path,
        dest: &mut dyn Vfs,
        dest_root: &Path,
    ) -> Result<(), Outcome> {
        let from = source_root.join(&row.path);
        let to = dest_root.join(&row.path);

        // Re-stat the source: a protocol that sends a length before the data
        // needs the current size, and a stale one corrupts the transfer rather
        // than merely misreporting it.
        let current = source
            .stat(&from)
            .map_err(|e| Outcome::from_error(&e, "the source is gone"))?;

        // Re-check the destination against the plan. Overwriting on the
        // strength of a snapshot that is no longer true is how a sync destroys
        // something the user never saw in the window.
        //
        // Read by *pane*, not as `row.dest`. A conflict row stores both sides
        // by pane, because until it is resolved neither is the destination --
        // so after resolving to keep-remote, `row.dest` is the remote side
        // while the write goes locally. Comparing those made every such
        // resolution report the destination as changed and skip itself.
        if let Some(planned) = row.side_of(effective_target_pane(row)) {
            match dest.stat(&to) {
                Ok(now) if Side::from_entry(&now) != planned => {
                    return Err(Outcome::SkippedStale {
                        why: "the destination changed after the plan was built".into(),
                    });
                }
                Ok(_) => {}
                // Planned as an overwrite and now absent: writing it is still
                // the intent.
                Err(e) if e.is_not_found() => {}
                Err(e) => return Err(Outcome::from_error(&e, "")),
            }
        }

        // "Keep both": rename the file about to be displaced instead of
        // letting the write replace it. Done before a byte is sent, so a
        // transfer that fails half way has still not lost the old version.
        //
        // The winner then lands at the original name on both sides, which is
        // what makes the pair converge -- leaving each side its own version
        // under the original name would raise the same conflict for ever.
        if row.resolution.is_some_and(Resolution::preserves_displaced)
            && !self.settings.conflict_suffix.is_empty()
        {
            let aside = suffixed(&to, &self.settings.conflict_suffix);
            match dest.rename(&to, &aside) {
                Ok(()) => {
                    tracing::info!(
                        "kept the displaced copy of {} as {}",
                        row.path.display(),
                        aside.display()
                    );
                }
                // Nothing there to displace, which is fine: the conflict was
                // between an edit and a deletion.
                Err(e) if e.is_not_found() => {}
                Err(e) => {
                    return Err(Outcome::Failed {
                        why: format!("could not keep the displaced copy: {e}"),
                    });
                }
            }
        }

        let partial = partial_path(&to, &self.settings.partial_suffix);
        let metadata = WriteMetadata::from_entry(&current);

        // Resume, if a partial file from an earlier run is there and both ends
        // can pick up mid-file. Anything longer than the source is debris from
        // a different version of the file, so it is discarded rather than
        // appended to.
        let resumed_from = if self.settings.resume
            && source.capabilities().ranged_writes
            && dest.capabilities().ranged_writes
        {
            match dest.stat(&partial) {
                Ok(existing) if existing.size < current.size => existing.size,
                Ok(_) => {
                    let _ = dest.remove_file(&partial);
                    0
                }
                Err(_) => 0,
            }
        } else {
            let _ = dest.remove_file(&partial);
            0
        };

        let reader = source
            .open_read(&from, resumed_from)
            .map_err(|e| Outcome::from_error(&e, "reading"))?;

        let writer = dest
            .open_write(&partial, &metadata, resumed_from > 0)
            .map_err(|e| Outcome::from_error(&e, "writing"))?;

        if resumed_from > 0 {
            tracing::info!(
                "resuming {} from {resumed_from} of {} bytes",
                row.path.display(),
                current.size
            );
        }

        self.active = Some(Active {
            row_index: index,
            path: row.path.clone(),
            // The destination resolved here, from the root this row is
            // actually writing to, rather than re-derived at completion.
            to,
            partial,
            source: reader,
            dest: Some(writer),
            metadata,
            done: resumed_from,
            total: current.size,
            resumed_from,
        });

        // Bytes already on disk count towards the aggregate, or resuming a
        // half-done file would make the bar go backwards.
        self.bytes_done = self.bytes_done.saturating_add(resumed_from);

        Ok(())
    }

    /// Copy up to [`CHUNK`] bytes of the file in flight.
    fn copy_chunk(&mut self, dest: &mut dyn Vfs) {
        let Some(active) = &mut self.active else {
            return;
        };

        let mut buffer = vec![0u8; CHUNK];
        let read = match std::io::Read::read(&mut active.source, &mut buffer) {
            Ok(count) => count,
            Err(e) => {
                let path = active.path.clone();
                let index = active.row_index;
                self.fail_active(dest, index, &path, "reading", &e);
                return;
            }
        };

        if read == 0 {
            self.complete_active(dest);
            return;
        }

        let Some(writer) = active.dest.as_mut() else {
            return;
        };
        if let Err(e) = std::io::Write::write_all(writer, &buffer[..read]) {
            let path = active.path.clone();
            let index = active.row_index;
            self.fail_active(dest, index, &path, "writing", &e);
            return;
        }

        active.done = active.done.saturating_add(read as u64);
        self.bytes_done = self.bytes_done.saturating_add(read as u64);
        self.update_rate();
    }

    /// Finish the file in flight: close the streams and rename it into place.
    fn complete_active(&mut self, dest: &mut dyn Vfs) {
        let Some(mut active) = self.active.take() else {
            return;
        };

        let row = self.plan.rows[active.row_index].clone();
        let to = active.to.clone();

        // A short read means the file changed while being copied. Writing what
        // was read would put a truncated file at the destination, which is
        // worse than not copying at all.
        if active.done != active.total {
            if let Some(writer) = active.dest.take() {
                let _ = writer.finish();
            }
            let _ = dest.remove_file(&active.partial);
            self.report.applied.push(Applied {
                path: active.path.clone(),
                action: row.action,
                outcome: Outcome::Failed {
                    why: format!(
                        "the source changed while being read ({} bytes of {})",
                        active.done, active.total
                    ),
                },
            });
            return;
        }

        if let Some(writer) = active.dest.take() {
            if let Err(e) = writer.finish() {
                let _ = dest.remove_file(&active.partial);
                self.report.applied.push(Applied {
                    path: active.path.clone(),
                    action: row.action,
                    outcome: Outcome::Failed {
                        why: format!("closing the destination: {e}"),
                    },
                });
                return;
            }
        }

        // Reading is finished too; a protocol stream has to be closed or the
        // channel leaks for the rest of the session.
        if let Err(e) = active.source.finish() {
            tracing::debug!("closing the read of {}: {e}", active.path.display());
        }

        if let Err(e) =
            super::executor::move_into_place(dest, &active.partial, &to, row.dest.is_some())
        {
            let _ = dest.remove_file(&active.partial);
            self.report.applied.push(Applied {
                path: active.path.clone(),
                action: row.action,
                outcome: Outcome::Failed {
                    why: format!("renaming into place: {e}"),
                },
            });
            return;
        }

        // Timestamps again after the rename: some backends apply them to the
        // partial name and lose them in the move, and a destination stamped
        // "now" looks newer than its source -- which would make the next sync
        // in the other direction copy it back.
        if active.metadata.mtime.is_some() {
            if let Err(e) = dest.set_times(&to, &active.metadata) {
                tracing::debug!("could not restamp {}: {e}", to.display());
            }
        }

        self.report.bytes = self
            .report
            .bytes
            .saturating_add(active.done.saturating_sub(active.resumed_from));
        self.report.applied.push(Applied {
            path: active.path,
            action: row.action,
            outcome: Outcome::Transferred { bytes: active.done },
        });
    }

    /// Abandon the file in flight with an error.
    /// Record the file in flight as failed, and stop if the session is why.
    ///
    /// `error` is the I/O failure as it came off the stream. It is classified
    /// here rather than stringified at the call site, because a write that
    /// failed with `BrokenPipe` is not a fact about the file -- it is the
    /// connection going, and the rows behind it will all say the same.
    ///
    /// Returns whether the run is over.
    fn fail_active(
        &mut self,
        dest: &mut dyn Vfs,
        index: usize,
        path: &Path,
        context: &str,
        error: &std::io::Error,
    ) -> bool {
        let action = self.plan.rows[index].action;
        if let Some(mut active) = self.active.take() {
            if let Some(writer) = active.dest.take() {
                let _ = writer.finish();
            }
            // The partial file stays only if resume is on: it is the point of
            // having one. Otherwise it would show up in the next plan as a
            // file to sync back.
            if !self.settings.resume {
                let _ = dest.remove_file(&active.partial);
            }
        }

        // Routed through `VfsError::Io` so that one predicate decides what a
        // dead socket looks like, wherever the error surfaced. Its `Display`
        // is `{context}: {source}`, which is the message this already wrote.
        let outcome = Outcome::from_error(
            &crate::vfs::VfsError::Io {
                context: context.to_string(),
                source: std::io::Error::new(error.kind(), error.to_string()),
            },
            "",
        );
        let dropped = outcome.ends_the_run();

        self.report.applied.push(Applied {
            path: path.to_path_buf(),
            action,
            outcome,
        });

        if dropped {
            self.abandon_the_rest();
        }
        dropped
    }

    /// Drop the file in flight because the user cancelled.
    fn abandon_active(&mut self, dest: &mut dyn Vfs) {
        let Some(mut active) = self.active.take() else {
            return;
        };

        if let Some(writer) = active.dest.take() {
            let _ = writer.finish();
        }

        // Cancelling keeps the partial file when resume is on, so picking the
        // sync up again does not re-send what already went.
        if !self.settings.resume {
            let _ = dest.remove_file(&active.partial);
        }

        self.report.applied.push(Applied {
            path: active.path,
            action: self.plan.rows[active.row_index].action,
            outcome: Outcome::Cancelled {
                partial_bytes: active.done,
            },
        });
    }

    fn finish(&mut self) {
        self.state = State::Finished;
        self.queue.clear();
        self.report.not_attempted = self.not_attempted;
    }

    /// Update the smoothed throughput.
    fn update_rate(&mut self) {
        const WINDOW: Duration = Duration::from_millis(500);
        // Exponential smoothing. A raw bytes-per-sample figure jumps around so
        // much that the ETA built on it is unreadable.
        const SMOOTHING: f64 = 0.3;

        let elapsed = self.sample.0.elapsed();
        if elapsed < WINDOW {
            return;
        }

        let moved = self.bytes_done.saturating_sub(self.sample.1);
        let instant = moved as f64 / elapsed.as_secs_f64();

        self.rate_bytes_per_sec = if self.rate_bytes_per_sec <= 0.0 {
            instant
        } else {
            SMOOTHING * instant + (1.0 - SMOOTHING) * self.rate_bytes_per_sec
        };

        self.sample = (Instant::now(), self.bytes_done);
    }
}

/// `path` with a suffix appended to its file name.
pub fn suffixed(path: &Path, suffix: &str) -> PathBuf {
    let mut name = path
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_default();
    name.push_str(suffix);
    path.with_file_name(name)
}

/// `path` with the partial-transfer suffix appended.
pub fn partial_path(path: &Path, suffix: &str) -> PathBuf {
    let mut name = path
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_default();
    name.push_str(suffix);
    path.with_file_name(name)
}

/// Format a duration as `1m 23s`, for the ETA.
pub fn format_duration(d: Duration) -> String {
    let secs = d.as_secs();
    if secs < 60 {
        format!("{secs}s")
    } else if secs < 3600 {
        format!("{}m {:02}s", secs / 60, secs % 60)
    } else {
        format!("{}h {:02}m", secs / 3600, (secs % 3600) / 60)
    }
}

#[cfg(test)]
mod tests {
    use std::fs;

    use filetime::FileTime;
    use tempfile::TempDir;

    use super::*;
    use crate::{
        config::Config,
        sync::diff::{self, Direction, Endpoint},
        vfs::LocalFs,
    };

    fn write(path: &Path, content: &[u8], epoch: i64) {
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent).unwrap();
        }
        fs::write(path, content).unwrap();
        filetime::set_file_mtime(path, FileTime::from_unix_time(epoch, 0)).unwrap();
    }

    struct Trees {
        _dir: TempDir,
        left: PathBuf,
        right: PathBuf,
    }

    fn trees() -> Trees {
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

    fn build(t: &Trees, mirror: bool) -> Plan {
        let mut source = LocalFs::new();
        let mut dest = LocalFs::new();
        diff::plan(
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
                delete_extraneous: mirror,
            },
            &Config::default(),
        )
    }

    fn transfer(plan: Plan, resume: bool) -> Transfer {
        Transfer::new(
            plan,
            Settings {
                resume,
                ..Settings::transient(DeletePolicy::Remove)
            },
        )
    }

    /// Run to completion, counting steps so a test can assert it really was
    /// incremental rather than one blocking call.
    fn drain(t: &Trees, transfer: &mut Transfer) -> usize {
        let mut source = LocalFs::new();
        let mut dest = LocalFs::new();
        let mut steps = 0;
        while !transfer.step(&mut source, &t.left, &mut dest, &t.right) {
            steps += 1;
            assert!(steps < 100_000, "the transfer did not terminate");
        }
        steps
    }

    #[test]
    fn a_transfer_copies_a_file() {
        let t = trees();
        write(&t.left.join("a.txt"), b"hello", 1_700_000_000);

        let mut transfer = transfer(build(&t, false), true);
        drain(&t, &mut transfer);

        assert!(transfer.is_finished());
        assert_eq!(transfer.report().failures().count(), 0);
        assert_eq!(fs::read_to_string(t.right.join("a.txt")).unwrap(), "hello");
    }

    /// The reason the state machine exists: work has to happen in slices, so
    /// the UI can draw between them.
    #[test]
    fn a_large_file_takes_several_steps() {
        let t = trees();
        // Three chunks' worth.
        let payload = vec![b'x'; CHUNK * 3];
        write(&t.left.join("big.bin"), &payload, 1_000_000);

        let mut transfer = transfer(build(&t, false), true);
        let steps = drain(&t, &mut transfer);

        assert!(
            steps >= 3,
            "a {}-byte file should take at least three chunks, took {steps}",
            payload.len()
        );
        assert_eq!(
            fs::read(t.right.join("big.bin")).unwrap().len(),
            payload.len()
        );
    }

    #[test]
    fn progress_is_reported_while_copying() {
        let t = trees();
        write(&t.left.join("big.bin"), &vec![b'x'; CHUNK * 3], 1_000_000);

        let mut transfer = transfer(build(&t, false), true);
        let mut source = LocalFs::new();
        let mut dest = LocalFs::new();

        // Step until a file is in flight with some bytes done.
        let mut seen_partial_progress = false;
        for _ in 0..50 {
            if transfer.step(&mut source, &t.left, &mut dest, &t.right) {
                break;
            }
            if let Some(current) = transfer.current() {
                if current.done > 0 && current.done < current.total {
                    assert_eq!(current.path, Path::new("big.bin"));
                    assert!(current.fraction() > 0.0 && current.fraction() < 1.0);
                    assert!(transfer.fraction() > 0.0);
                    seen_partial_progress = true;
                }
            }
        }

        assert!(
            seen_partial_progress,
            "a multi-chunk file should report partial progress"
        );
    }

    #[test]
    fn the_aggregate_total_is_the_sum_of_the_included_rows() {
        let t = trees();
        write(&t.left.join("a"), b"12345", 1_000_000);
        write(&t.left.join("b"), b"1234567890", 1_000_000);

        let transfer = transfer(build(&t, false), true);
        assert_eq!(transfer.total_bytes(), 15);
        assert_eq!(transfer.remaining_files(), 2);
    }

    #[test]
    fn a_zero_length_file_reports_as_complete_rather_than_stuck() {
        let current = Current {
            path: "empty".into(),
            done: 0,
            total: 0,
        };
        assert_eq!(current.fraction(), 1.0);
    }

    #[test]
    fn an_empty_plan_is_finished_immediately() {
        let t = trees();
        let mut transfer = transfer(build(&t, false), true);
        assert!(transfer.is_finished());

        let mut source = LocalFs::new();
        let mut dest = LocalFs::new();
        assert!(transfer.step(&mut source, &t.left, &mut dest, &t.right));
    }

    #[test]
    fn pausing_stops_progress_and_resuming_continues() {
        let t = trees();
        write(&t.left.join("big.bin"), &vec![b'x'; CHUNK * 3], 1_000_000);

        let mut transfer = transfer(build(&t, false), true);
        let mut source = LocalFs::new();
        let mut dest = LocalFs::new();

        // Get one chunk in.
        for _ in 0..3 {
            transfer.step(&mut source, &t.left, &mut dest, &t.right);
        }
        transfer.pause();
        assert_eq!(transfer.state(), State::Paused);

        let before = transfer.bytes_done();
        for _ in 0..10 {
            assert!(
                !transfer.step(&mut source, &t.left, &mut dest, &t.right),
                "a paused transfer must not report itself finished"
            );
        }
        assert_eq!(
            transfer.bytes_done(),
            before,
            "a paused transfer must not move bytes"
        );

        transfer.resume();
        drain(&t, &mut transfer);
        assert_eq!(
            fs::read(t.right.join("big.bin")).unwrap().len(),
            CHUNK * 3,
            "resuming has to finish the file"
        );
    }

    #[test]
    fn toggling_pause_flips_between_the_two_states() {
        let t = trees();
        write(&t.left.join("a"), b"x", 1_000_000);
        let mut transfer = transfer(build(&t, false), true);

        assert_eq!(transfer.state(), State::Running);
        transfer.toggle_pause();
        assert_eq!(transfer.state(), State::Paused);
        transfer.toggle_pause();
        assert_eq!(transfer.state(), State::Running);
    }

    /// Cancelling has to stop promptly and leave what was already finished
    /// alone.
    #[test]
    fn cancelling_stops_and_keeps_the_completed_files() {
        let t = trees();
        write(&t.left.join("a-small"), b"done", 1_000_000);
        write(&t.left.join("b-big.bin"), &vec![b'x'; CHUNK * 4], 1_000_000);

        let mut transfer = transfer(build(&t, false), false);
        let mut source = LocalFs::new();
        let mut dest = LocalFs::new();

        // Let the small file finish and the big one start.
        for _ in 0..5 {
            transfer.step(&mut source, &t.left, &mut dest, &t.right);
        }

        transfer.cancel();
        assert!(transfer.step(&mut source, &t.left, &mut dest, &t.right));
        assert!(transfer.is_finished());

        assert_eq!(
            fs::read_to_string(t.right.join("a-small")).unwrap(),
            "done",
            "a file that finished before the cancel stays finished"
        );
        assert!(
            !t.right.join("b-big.bin").exists(),
            "the file in flight must not be left half-written at its real name"
        );
        // With resume off, no partial debris either.
        let leftovers: Vec<_> = fs::read_dir(&t.right)
            .unwrap()
            .filter_map(Result::ok)
            .map(|e| e.file_name().to_string_lossy().into_owned())
            .filter(|n| n.contains("lazysync-part"))
            .collect();
        assert!(leftovers.is_empty(), "{leftovers:?}");
    }

    #[test]
    fn a_cancelled_file_is_reported_as_cancelled() {
        let t = trees();
        write(&t.left.join("big.bin"), &vec![b'x'; CHUNK * 4], 1_000_000);

        let mut transfer = transfer(build(&t, false), false);
        let mut source = LocalFs::new();
        let mut dest = LocalFs::new();

        for _ in 0..2 {
            transfer.step(&mut source, &t.left, &mut dest, &t.right);
        }
        transfer.cancel();
        transfer.step(&mut source, &t.left, &mut dest, &t.right);

        let cancelled: Vec<_> = transfer
            .report()
            .applied
            .iter()
            .filter(|a| matches!(a.outcome, Outcome::Cancelled { .. }))
            .collect();
        assert_eq!(cancelled.len(), 1, "{:?}", transfer.report().applied);
    }

    /// With resume on, a cancelled transfer leaves the partial file so the
    /// next run does not re-send what already went.
    #[test]
    fn cancelling_with_resume_on_keeps_the_partial_file() {
        let t = trees();
        write(&t.left.join("big.bin"), &vec![b'x'; CHUNK * 4], 1_000_000);

        let mut transfer = transfer(build(&t, false), true);
        let mut source = LocalFs::new();
        let mut dest = LocalFs::new();

        for _ in 0..2 {
            transfer.step(&mut source, &t.left, &mut dest, &t.right);
        }
        transfer.cancel();
        transfer.step(&mut source, &t.left, &mut dest, &t.right);

        assert!(
            t.right.join("big.bin.lazysync-part").exists(),
            "the partial file is the whole point of resuming"
        );
    }

    /// And the payoff: a second run picks up where the first stopped.
    #[test]
    fn a_resumed_transfer_continues_from_the_partial_file() {
        let t = trees();
        let payload = vec![b'x'; CHUNK * 4];
        write(&t.left.join("big.bin"), &payload, 1_000_000);

        // First attempt, cancelled part-way.
        let mut first = transfer(build(&t, false), true);
        let mut source = LocalFs::new();
        let mut dest = LocalFs::new();
        for _ in 0..3 {
            first.step(&mut source, &t.left, &mut dest, &t.right);
        }
        first.cancel();
        first.step(&mut source, &t.left, &mut dest, &t.right);

        let partial_size = fs::metadata(t.right.join("big.bin.lazysync-part"))
            .unwrap()
            .len();
        assert!(partial_size > 0 && partial_size < payload.len() as u64);

        // Second attempt resumes.
        let mut second = transfer(build(&t, false), true);
        drain(&t, &mut second);

        assert_eq!(
            fs::read(t.right.join("big.bin")).unwrap(),
            payload,
            "the resumed file has to be byte-identical, not just the right length"
        );
        assert!(
            second.report().bytes < payload.len() as u64,
            "resuming should re-send less than the whole file: sent {} of {}",
            second.report().bytes,
            payload.len()
        );
    }

    /// A partial file longer than the source is debris from a different
    /// version. Appending to it would produce a corrupt file.
    #[test]
    fn an_oversized_partial_file_is_discarded_rather_than_resumed() {
        let t = trees();
        write(&t.left.join("a"), b"short", 1_000_000);
        write(&t.right.join("a.lazysync-part"), b"much longer debris", 500);

        let mut transfer = transfer(build(&t, false), true);
        drain(&t, &mut transfer);

        assert_eq!(
            fs::read_to_string(t.right.join("a")).unwrap(),
            "short",
            "the stale partial must be thrown away, not appended to"
        );
    }

    /// Transfers before deletions: a mirror that deletes first leaves the
    /// destination missing files the sync was about to provide.
    #[test]
    fn transfers_are_queued_before_deletions() {
        let t = trees();
        write(&t.left.join("keep"), b"x", 1_000_000);
        write(&t.right.join("keep"), b"x", 1_000_000);
        write(&t.left.join("new"), b"y", 1_000_000);
        write(&t.right.join("gone"), b"z", 1_000_000);

        let mut plan = build(&t, true);
        super::super::safety::check(&mut plan, &crate::config::Safety::default());
        assert!(plan.refusal.is_none(), "{:?}", plan.refusal);

        let mut transfer = transfer(plan, true);
        drain(&t, &mut transfer);

        let order: Vec<&Action> = transfer
            .report()
            .applied
            .iter()
            .map(|a| &a.action)
            .collect();
        let first_delete = order.iter().position(|a| **a == Action::Delete);
        let last_transfer = order
            .iter()
            .rposition(|a| matches!(a, Action::Create | Action::Overwrite));

        if let (Some(delete), Some(transfer_at)) = (first_delete, last_transfer) {
            assert!(
                transfer_at < delete,
                "deletions must come after transfers: {order:?}"
            );
        }
    }

    #[test]
    fn nested_directories_are_created_before_their_contents() {
        let t = trees();
        write(&t.left.join("a/b/c/deep.txt"), b"deep", 1_000_000);

        let mut transfer = transfer(build(&t, false), true);
        drain(&t, &mut transfer);

        assert_eq!(transfer.report().failures().count(), 0);
        assert_eq!(
            fs::read_to_string(t.right.join("a/b/c/deep.txt")).unwrap(),
            "deep"
        );
    }

    #[test]
    fn the_eta_is_absent_until_there_is_a_rate() {
        let t = trees();
        write(&t.left.join("a"), b"x", 1_000_000);
        let transfer = transfer(build(&t, false), true);

        assert!(
            transfer.eta().is_none(),
            "a made-up ETA in the first second is worse than none"
        );
        assert_eq!(transfer.rate(), 0.0);
    }

    #[test]
    fn durations_format_readably() {
        assert_eq!(format_duration(Duration::from_secs(0)), "0s");
        assert_eq!(format_duration(Duration::from_secs(45)), "45s");
        assert_eq!(format_duration(Duration::from_secs(83)), "1m 23s");
        assert_eq!(format_duration(Duration::from_secs(3725)), "1h 02m");
    }

    #[test]
    fn the_partial_suffix_is_appended_to_the_whole_name() {
        assert_eq!(
            partial_path(Path::new("/srv/notes.md"), ".lazysync-part"),
            PathBuf::from("/srv/notes.md.lazysync-part")
        );
        assert_eq!(
            partial_path(Path::new("/srv/a.tar.gz"), ".part"),
            PathBuf::from("/srv/a.tar.gz.part")
        );
    }

    #[test]
    fn timestamps_survive_a_chunked_transfer() {
        let t = trees();
        write(
            &t.left.join("big.bin"),
            &vec![b'x'; CHUNK * 2],
            1_700_000_000,
        );

        let mut transfer = transfer(build(&t, false), true);
        drain(&t, &mut transfer);

        let landed =
            FileTime::from_last_modification_time(&fs::metadata(t.right.join("big.bin")).unwrap());
        assert_eq!(
            landed.unix_seconds(),
            1_700_000_000,
            "a timestamp lost in a chunked write makes the next sync re-copy the file"
        );
    }
}

#[cfg(test)]
mod dropped_session {
    use std::path::{Path, PathBuf};

    use super::{
        super::{
            executor::Outcome,
            plan::{self, Action, Plan},
            safety::DeletePolicy,
        },
        Settings, Transfer,
    };
    use crate::vfs::{Entry, EntryKind, LocalFs, Vfs, VfsError, WriteMetadata};

    /// A backend whose session has died: every call reports a lost
    /// connection, which is what a dead FTPS socket does to a queue.
    struct Dead {
        asked: usize,
    }

    impl Dead {
        fn gone<T>(&mut self, what: &str) -> Result<T, VfsError> {
            self.asked += 1;
            Err(VfsError::ConnectionLost {
                context: what.to_string(),
                message: "Connection error: Resource temporarily unavailable".into(),
            })
        }
    }

    impl Vfs for Dead {
        fn scheme(&self) -> &str {
            "dead"
        }
        fn naming(&self) -> crate::vfs::Naming {
            LocalFs::new().naming()
        }
        fn capabilities(&self) -> crate::vfs::Capabilities {
            LocalFs::new().capabilities()
        }
        fn has_session(&self) -> bool {
            true
        }
        fn list(&mut self, path: &Path) -> Result<Vec<Entry>, VfsError> {
            self.gone(&format!("list {}", path.display()))
        }
        fn stat(&mut self, path: &Path) -> Result<Entry, VfsError> {
            self.gone(&format!("stat {}", path.display()))
        }
        fn is_dir(&mut self, _path: &Path) -> bool {
            false
        }
        fn create_dir(&mut self, path: &Path) -> Result<(), VfsError> {
            self.gone(&format!("mkdir {}", path.display()))
        }
        fn read_into(
            &mut self,
            path: &Path,
            _dest: &mut (dyn std::io::Write + Send),
        ) -> Result<u64, VfsError> {
            self.gone(&format!("read {}", path.display()))
        }
        fn open_read(
            &mut self,
            path: &Path,
            _offset: u64,
        ) -> Result<Box<dyn crate::vfs::ReadHandle>, VfsError> {
            self.gone(&format!("read {}", path.display()))
        }
        fn open_write(
            &mut self,
            path: &Path,
            _metadata: &WriteMetadata,
            _append: bool,
        ) -> Result<Box<dyn crate::vfs::WriteHandle>, VfsError> {
            self.gone(&format!("write {}", path.display()))
        }
        fn write_from(
            &mut self,
            path: &Path,
            _metadata: &WriteMetadata,
            _src: &mut (dyn std::io::Read + Send),
        ) -> Result<u64, VfsError> {
            self.gone(&format!("write {}", path.display()))
        }
        fn set_times(&mut self, path: &Path, _m: &WriteMetadata) -> Result<(), VfsError> {
            self.gone(&format!("times {}", path.display()))
        }
        fn set_mode(&mut self, path: &Path, _mode: u32) -> Result<(), VfsError> {
            self.gone(&format!("mode {}", path.display()))
        }
        fn remove_file(&mut self, path: &Path) -> Result<(), VfsError> {
            self.gone(&format!("rm {}", path.display()))
        }
        fn remove_dir_all(&mut self, path: &Path) -> Result<(), VfsError> {
            self.gone(&format!("rm -r {}", path.display()))
        }
        fn rename(&mut self, from: &Path, _to: &Path) -> Result<(), VfsError> {
            self.gone(&format!("mv {}", from.display()))
        }
        fn home(&mut self) -> Option<PathBuf> {
            None
        }
        fn root(&self) -> PathBuf {
            PathBuf::from("/")
        }
    }

    fn entry(name: &str) -> Entry {
        Entry {
            name: name.into(),
            kind: EntryKind::File,
            size: 10,
            mtime: None,
            mode: None,
            symlink_target: None,
            symlink_to_dir: false,
        }
    }

    /// A mirror's worth of deletions against a server that has stopped
    /// answering.
    fn deletions(count: usize) -> Plan {
        let rows = (0..count)
            .map(|i| {
                plan::delete_row(
                    PathBuf::from(format!("gone-{i:03}.jpg")),
                    &entry(&format!("gone-{i:03}.jpg")),
                    crate::sync::compare::Method::SizeOnly,
                    1,
                )
            })
            .collect();

        Plan {
            rows,
            ..Plan::default()
        }
    }

    /// **A plan that moves no bytes still has to show progress.**
    ///
    /// Reported from a mirror removing a hundred and fifty files: `0% of the
    /// plan` for the whole run, then 100% the instant it ended. The bar was
    /// measuring bytes, a deletion moves none, so the only number it could
    /// show was zero -- while the number it wanted, how many of the hundred
    /// and fifty were gone, was sitting in the queue.
    #[test]
    fn a_deletion_only_plan_moves_its_bar() {
        use crate::vfs::LocalFs;

        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().to_path_buf();
        for i in 0..4 {
            std::fs::write(root.join(format!("gone-{i}.jpg")), b"x").unwrap();
        }

        let mut plan = Plan::default();
        plan.rows = (0..4)
            .map(|i| {
                plan::delete_row(
                    PathBuf::from(format!("gone-{i}.jpg")),
                    &entry(&format!("gone-{i}.jpg")),
                    crate::sync::compare::Method::SizeOnly,
                    1,
                )
            })
            .collect();

        let mut queue = Transfer::new(plan, Settings::transient(DeletePolicy::Remove));
        assert_eq!(queue.planned_rows(), 4);
        assert!(
            queue.fraction() < f64::EPSILON,
            "nothing has happened yet: {}",
            queue.fraction()
        );

        let mut local = LocalFs::new();
        let mut remote = LocalFs::new();
        let mut seen = Vec::new();
        while !queue.step(&mut local, &root, &mut remote, &root) {
            seen.push(queue.fraction());
        }

        // The point: it moved on the way, rather than jumping from nothing to
        // everything at the end.
        assert!(
            seen.iter().any(|f| *f > 0.0 && *f < 1.0),
            "the bar never showed partial progress: {seen:?}"
        );
        assert_eq!(queue.rows_done(), 4);
        assert!((queue.fraction() - 1.0).abs() < f64::EPSILON);

        // And the screen has something to name while it runs.
        assert!(
            queue
                .last_done()
                .is_some_and(|(action, _)| action == Action::Delete),
            "a deletion-only run must still say what it just did"
        );
    }

    /// **The reported run.** 150 deletions, an FTPS session that had already
    /// died, and a report of `150 failed` produced in eight seconds -- one
    /// `stat` failure per row, all saying the same thing about the same
    /// socket.
    #[test]
    fn a_dropped_session_ends_the_run_instead_of_failing_every_row() {
        let mut queue = Transfer::new(deletions(150), Settings::transient(DeletePolicy::Remove));

        let mut local = LocalFs::new();
        let mut remote = Dead { asked: 0 };
        let here = PathBuf::from("/tmp");

        let mut steps = 0;
        while !queue.step(&mut local, &here, &mut remote, &here) {
            steps += 1;
            assert!(steps < 1_000, "the queue did not stop");
        }

        let report = queue.report();
        assert_eq!(
            report.failures().count(),
            1,
            "one row reached the dead socket, not a hundred and fifty"
        );
        assert_eq!(remote.asked, 1, "and the socket was asked once");
        assert_eq!(report.not_attempted, 149);
        assert_eq!(report.succeeded(), 0);

        // The one row that got there says what happened, and the summary
        // tells the reader what to do about it.
        assert!(matches!(
            report.applied[0].outcome,
            Outcome::ConnectionLost { .. }
        ));
        assert!(
            report
                .stopped_because()
                .is_some_and(|why| why.contains("Connection error")),
            "{:?}",
            report.stopped_because()
        );
        let summary = report.summary();
        assert!(summary.contains("the connection dropped"), "{summary}");
        assert!(summary.contains("149 not attempted"), "{summary}");
    }
}
