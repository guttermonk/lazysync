//! Watching a tree walk that has not finished yet.
//!
//! Planning a sync is one long call that lists every directory on both sides
//! -- one network round trip each -- so it reports where it has got to. What
//! is done with that is the caller's business: everything headless uses
//! [`Silent`], which is what keeps `lazysync sync --yes` from needing a
//! terminal at all, and the TUI runs the walk on a worker thread that reports
//! through [`Shared`] while the main loop goes on drawing.
//!
//! **It used to own the thread that draws**, and a scan was therefore a
//! frozen application: no repaint, no keys, and -- because the stop key could
//! only be read between directories -- no way to stop it while it was inside
//! the listing that was taking the time. A server that went quiet froze
//! lazysync for as long as the socket's stall timeout allowed, which on a
//! control connection is two minutes. The spinner this module used to drive
//! painted its own row around ratatui to say something during that, and the
//! trade it was making is gone now along with it: the status line is drawn by
//! the renderer like everything else, because there is a renderer running.

use std::{
    path::Path,
    sync::{
        atomic::{AtomicBool, AtomicUsize, Ordering},
        Arc,
    },
};

/// Whether the walk should keep going.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Flow {
    Continue,
    /// The user asked to stop. The partial plan is discarded -- half a plan
    /// is not a plan, and showing one would invite confirming it.
    Cancel,
}

/// A unit of work the walk has just done.
#[derive(Debug, Clone, Copy)]
pub enum Step<'a> {
    /// A directory was listed on both sides. The path is relative to the
    /// sync root, which is the part worth showing.
    Directory(&'a Path),
    /// One entry was compared. Cheap and frequent: it is what keeps a
    /// spinner moving inside a directory of ten thousand files.
    Entry,
}

/// Somewhere for the walk to report to.
pub trait Progress {
    /// Called once before the first listing.
    fn start(&mut self, _label: &str) {}

    /// Called as the walk proceeds. Returning [`Flow::Cancel`] stops it.
    ///
    /// Implementations must be cheap: this runs once per entry, so anything
    /// that touches the terminal needs its own rate limit.
    fn step(&mut self, _step: Step<'_>) -> Flow {
        Flow::Continue
    }

    /// Asked before each listing, rather than after one.
    ///
    /// [`Self::step`] reports work that has *happened*, so it is the wrong
    /// place to notice a stop: by the time a directory can be reported, its
    /// listings have already been waited for. On a remote that wait is the
    /// whole cost of the directory -- seconds of it -- and a stop key that
    /// takes effect only once the thing you are trying to interrupt has
    /// finished is not one anybody believes works.
    ///
    /// It cannot interrupt a listing already in flight; nothing short of the
    /// socket's own timeout can. What it does is make sure no *further*
    /// listing is begun once the answer is no.
    fn keep_going(&mut self) -> Flow {
        Flow::Continue
    }

    /// Called once when the walk ends, cancelled or not.
    fn finish(&mut self) {}
}

/// Reports nothing and never cancels.
///
/// The default everywhere that is not a terminal: `lazysync sync --yes` from
/// cron, and every test that builds a plan directly.
pub struct Silent;

impl Progress for Silent {}

/// What a walk on a worker thread has got to, and whether it should stop.
///
/// Plain atomics rather than a channel. The reader wants *the latest* counts
/// once a frame, not every one of the forty thousand increments that produced
/// them, and a channel would have the main loop draining a backlog it is
/// going to throw away. The cancel flag goes the other way for the same
/// reason: one bit, written by whoever presses the key, read by the walk at
/// every step.
#[derive(Debug, Default)]
pub struct Counts {
    pub directories: AtomicUsize,
    pub entries: AtomicUsize,
    /// Set by the UI thread to ask the walk to stop.
    pub cancel: AtomicBool,
}

impl Counts {
    pub fn directories(&self) -> usize {
        self.directories.load(Ordering::Relaxed)
    }

    pub fn entries(&self) -> usize {
        self.entries.load(Ordering::Relaxed)
    }

    pub fn stop(&self) {
        self.cancel.store(true, Ordering::Relaxed);
    }

    /// Whether a stop has been asked for. What the status line reads to say
    /// that the key was received, which matters most in the case where the
    /// walk cannot act on it yet.
    pub fn stopping(&self) -> bool {
        self.cancel.load(Ordering::Relaxed)
    }
}

/// The sink a threaded walk reports through.
///
/// `Relaxed` throughout: these are a progress display and a stop request, not
/// a lock. A count read one step late is a spinner that is one step behind,
/// and a cancel noticed on the next entry rather than this one is a walk that
/// stops a millisecond later -- while the thing it is actually waiting for is
/// a directory listing from a server.
pub struct Shared {
    counts: Arc<Counts>,
}

impl Shared {
    pub const fn new(counts: Arc<Counts>) -> Self {
        Self { counts }
    }
}

impl Progress for Shared {
    fn keep_going(&mut self) -> Flow {
        if self.counts.stopping() {
            Flow::Cancel
        } else {
            Flow::Continue
        }
    }

    fn step(&mut self, step: Step<'_>) -> Flow {
        match step {
            Step::Directory(_) => self.counts.directories.fetch_add(1, Ordering::Relaxed),
            Step::Entry => self.counts.entries.fetch_add(1, Ordering::Relaxed),
        };

        if self.counts.cancel.load(Ordering::Relaxed) {
            Flow::Cancel
        } else {
            Flow::Continue
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Counts what it was told about, and stops after `limit` entries.
    struct Counter {
        dirs: usize,
        entries: usize,
        limit: usize,
    }

    impl Progress for Counter {
        fn step(&mut self, step: Step<'_>) -> Flow {
            match step {
                Step::Directory(_) => self.dirs += 1,
                Step::Entry => self.entries += 1,
            }
            if self.entries >= self.limit {
                Flow::Cancel
            } else {
                Flow::Continue
            }
        }
    }

    #[test]
    fn silent_always_continues() {
        assert_eq!(Silent.step(Step::Entry), Flow::Continue);
        assert_eq!(
            Silent.step(Step::Directory(Path::new("src"))),
            Flow::Continue
        );
    }

    #[test]
    fn a_watcher_can_ask_the_walk_to_stop() {
        let mut counter = Counter {
            dirs: 0,
            entries: 0,
            limit: 2,
        };

        assert_eq!(counter.step(Step::Entry), Flow::Continue);
        assert_eq!(counter.step(Step::Entry), Flow::Cancel);
        assert_eq!(counter.entries, 2);
    }
}
