//! Synchronized browsing.
//!
//! The rule is that each pane tracks a path *relative to its own anchor*, not
//! a mirrored absolute path. Enter `src/api` under `~/proj` and the other
//! pane goes to `src/api` under `/srv/www/proj`, whatever the two roots are.
//!
//! What makes this survive an asymmetric pair of trees is that a follower
//! which cannot find its counterpart directory does not stop and does not
//! lose its place: it stands on the path as a *ghost* (see
//! [`super::pane::PaneState::Ghost`]). The relative path is still correct, so
//! when the leader navigates back up, the follower's virtual path shortens
//! with it and the two re-couple without the user doing anything. A follower
//! that held a real path instead would be stranded at the last directory it
//! happened to find, which is the behaviour this exists to avoid.
//!
//! The relative path may also point *above* the anchor, and then the follower
//! climbs the same number of levels from its own: backing out of a paired
//! `…/private` and `/private` leaves the panes on `…/sandbox subdomain` and
//! `/`. Anchors are never moved by navigation, so returning to the paired
//! root puts the leader on its anchor, empties the relative path, and lands
//! the follower back on its own -- whatever the two roots are called.

use std::path::{Component, Path, PathBuf};

use crate::config::{Leader, OnMissing};

use super::pane::Pane;

/// Which pane is being followed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Side {
    Local = 0,
    Remote = 1,
}

impl Side {
    pub const fn index(self) -> usize {
        self as usize
    }

    pub const fn other(self) -> Self {
        match self {
            Self::Local => Self::Remote,
            Self::Remote => Self::Local,
        }
    }

    pub const fn from_index(index: usize) -> Self {
        if index == 0 {
            Self::Local
        } else {
            Self::Remote
        }
    }
}

/// What a follow attempt did, so the caller can report it and so
/// `on_missing = "ask"` has something to ask about.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Followed {
    /// The follower moved to a real directory.
    Moved(PathBuf),
    /// The counterpart does not exist; the follower is standing on it as a
    /// ghost.
    Ghosted(PathBuf),
    /// The follower held position and the panes are now out of step.
    Desynced,
    /// The follower created the missing directory and moved into it.
    Created(PathBuf),
    /// `on_missing = "ask"`: the caller should ask before creating `0`.
    NeedsPermission(PathBuf),
    /// The leader went up further than the follower's side can go: there is
    /// no directory above the follower's filesystem root to move to. The
    /// follower holds and **the pairing is kept**, so coming back down
    /// re-couples the panes.
    OutsideRoot,
}

/// Move the follower to match the leader.
///
/// `leader` is the pane that just navigated; `follower` is the other one.
pub fn follow(leader: &mut Pane, follower: &mut Pane, on_missing: OnMissing) -> Followed {
    // The relative path is allowed to be `../..`-shaped, and that is the
    // whole of how going *up* out of the paired root works: the follower
    // climbs the same number of levels from its own anchor. Back out of
    // `…/sandbox subdomain/private` paired with `/private` and the other pane
    // goes to `…/sandbox subdomain` and `/` -- which is what anyone watching
    // two panes move together expects, and what lets you reach the rest of
    // the project without the pairing being in the way.
    //
    // This held position instead, and before that it re-anchored both panes
    // where they stood. **Re-anchoring is the one thing not to do here**: one
    // press of the parent key destroyed the pairing the bookmark had
    // established, and because the roots usually have different names --
    // `sandbox subdomain` paired with `www` -- walking back into the
    // directory you just left pointed the follower at a sibling that does not
    // exist.
    //
    // Climbing has neither problem, because the relative path is recomputed
    // from the anchors every time rather than accumulated. Walking back into
    // the paired root puts the leader *on* its anchor, so the relative path
    // is empty again and the follower returns to its own anchor whatever the
    // two are called. Above the roots the correspondence is by name, like
    // everywhere else, so a directory the other side does not have under that
    // name ghosts -- and backing out of it re-couples, exactly as it does
    // below the root.
    let relative = relative_position(leader);

    // Up past the follower's own filesystem root is the one ascent with no
    // answer. It holds, keeping the pairing, which is what makes coming back
    // down re-couple.
    let Some(target) = resolve(&follower.sync_root, &relative) else {
        return Followed::OutsideRoot;
    };

    // Already there: nothing to do, and no spurious reload.
    if follower.path() == target {
        return Followed::Moved(target);
    }

    if follower.has_dir(&target) {
        follower.navigate_to(target.clone());
        return Followed::Moved(target);
    }

    match on_missing {
        OnMissing::Ghost => {
            follower.ghost_at(target.clone());
            Followed::Ghosted(target)
        }
        OnMissing::Stay => Followed::Desynced,
        OnMissing::Create => match follower.create_dir(&target) {
            Ok(()) => {
                follower.navigate_to(target.clone());
                Followed::Created(target)
            }
            Err(e) => {
                // A failed mkdir must not strand the follower: ghosting keeps
                // the panes coupled so backing out still works.
                tracing::warn!("could not create {}: {e}", target.display());
                follower.ghost_at(target.clone());
                Followed::Ghosted(target)
            }
        },
        OnMissing::Ask => Followed::NeedsPermission(target),
    }
}

/// Where `to` stands relative to `from`, with `..` for each level above it.
///
/// `Path::strip_prefix` answers only the descending half of this, and the
/// ascending half is what makes a pane above its anchor followable at all.
/// Lexical, like everything else about these paths: one side of the pair is
/// usually a remote with no `canonicalize` to call, and a local pane that
/// walked into a symlinked directory expects `..` to go back where it came
/// from rather than to the link target's parent.
fn relative_path(from: &Path, to: &Path) -> PathBuf {
    let mut from = from.components().peekable();
    let mut to = to.components().peekable();

    while let (Some(here), Some(there)) = (from.peek(), to.peek()) {
        if here != there {
            break;
        }
        from.next();
        to.next();
    }

    let mut out = PathBuf::new();
    for _ in from {
        out.push("..");
    }
    for component in to {
        out.push(component.as_os_str());
    }
    out
}

/// Apply a relative path to a root, resolving `..` without touching the disk.
///
/// `None` when it climbs past the root itself -- `/private` asked to go up
/// two levels. There is no directory there to put the follower in, and
/// clamping at `/` would be worse than holding: the two panes would be at
/// depths that no longer correspond, so coming back down would land the
/// follower somewhere it was never asked to be.
fn resolve(root: &Path, relative: &Path) -> Option<PathBuf> {
    let mut out = root.to_path_buf();

    for component in relative.components() {
        match component {
            Component::ParentDir => {
                if !out.pop() {
                    return None;
                }
            }
            Component::CurDir => {}
            other => out.push(other.as_os_str()),
        }
    }

    Some(out)
}

/// Put the follower's cursor and viewport where the leader's are.
///
/// [`follow`] keeps the two panes in the same *directory*; this keeps them on
/// the same *row* of it. Browsing a pair of corresponding trees side by side
/// is a comparison, and a comparison wants row N next to row N -- scrolling
/// one pane forty files down while the other sits at the top means reading
/// two unrelated parts of two directories and calling it synchronized.
///
/// **By name where both sides have it, by ordinal position where they do
/// not.** This was ordinal only, with the reasoning that union view already
/// lines equal names up and a second alignment here would be a feature that
/// looks like it and disagrees with it. The disagreement never arrives: this
/// only acts where *both* listings contain the name, which is precisely the
/// case union view renders as one row. Where they differ it does nothing new,
/// so there is no second answer to contradict the first with.
///
/// What the ordinal rule cost was visible as soon as the two directories were
/// not identical. One extra entry near the top of one side -- a `.zed/` the
/// other does not have -- and every row below it is highlighted against
/// something unrelated, under a title saying both panes are on the same path.
/// Two cursors that name the same file are what "synchronized" means to
/// anyone reading it.
///
/// The viewport follows the cursor rather than the leader's offset, so the
/// two highlighted rows sit on the same screen line. With no name match that
/// reduces to exactly the old arithmetic. Both are clamped by the follower's
/// own length, so a shorter directory stops at its last entry rather than
/// scrolling into blank space; a ghosted follower has no entries at all,
/// which clamps to zero and costs nothing.
pub fn follow_cursor(leader: &Pane, follower: &mut Pane) {
    // Ordinal first, so a name with no counterpart lands where it always did.
    follower.set_cursor(leader.cursor());

    // Then by name, which `select_name` applies only if the follower has it.
    if let Some(name) = leader.selected().map(|entry| entry.name.clone()) {
        follower.select_name(&name);
    }

    // The viewport moves by however far the name match moved the cursor, so
    // the two highlighted rows land on the same screen line. With no match
    // the shift is zero and this is the leader's own offset, as before.
    //
    // Decided here rather than left to the renderer, which would pull a
    // too-large offset back on its own -- but only after drawing one frame
    // from it, which the follower would show as a flash.
    let (here, there) = (follower.cursor(), leader.cursor());
    let scroll = if here >= there {
        leader.scroll + (here - there)
    } else {
        leader.scroll.saturating_sub(there - here)
    };

    follower.scroll = scroll.min(follower.len().saturating_sub(1));
}

/// Which pane leads, given the configured policy and which pane has focus.
pub const fn leader_side(policy: Leader, focused: Side) -> Side {
    match policy {
        Leader::Focused => focused,
        Leader::Local => Side::Local,
        Leader::Remote => Side::Remote,
    }
}

/// Anchor both panes where they currently stand.
///
/// Called when synchronized browsing is switched on, so that the two
/// directories you are looking at become the pair that moves together --
/// rather than retroactively yanking one pane somewhere else.
pub fn anchor_both(panes: &mut [Pane; 2]) {
    for pane in panes.iter_mut() {
        pane.reanchor();
    }
}

/// Where this pane stands relative to its own anchor, `..` included.
///
/// The question [`follow`] answers for the leader, asked about one pane on
/// its own -- which is what the status bar, the pane titles and union view
/// need, and what keeps all four agreeing about where the panes are.
///
/// [`Pane::relative_to_sync_root`] is the stricter form: it answers `None`
/// above the anchor, which is the right answer to "is this inside the paired
/// tree" and the wrong one to "where is this, relative to the pairing".
pub fn relative_position(pane: &Pane) -> PathBuf {
    relative_path(&pane.sync_root, pane.path())
}

/// Whether the panes are where synchronized browsing would put them.
///
/// Above the paired roots as well as below them. Both panes one level up and
/// in a directory of the same name are `../www` and `../www`: in step, moving
/// together, and the status bar used to badge that as a desync because the
/// test it ran -- strip the anchor off, require both to succeed -- cannot
/// describe a pane above its own root at all.
///
/// Asked in both directions rather than by comparing the two relative paths,
/// because above the roots they are not required to agree: a follower sent to
/// `<its root>/../x` can land back *on* its own root, where its own relative
/// path is empty while the leader's is `../x`. One pane standing exactly
/// where a follow would leave it is the fact the badge is about, and it is
/// true from whichever side asks.
pub fn in_step(panes: &[Pane; 2]) -> bool {
    let would_be = |leader: &Pane, follower: &Pane| {
        resolve(&follower.sync_root, &relative_position(leader)).as_deref() == Some(follower.path())
    };

    would_be(&panes[0], &panes[1]) || would_be(&panes[1], &panes[0])
}

/// The relative path both panes are on, for the status bar.
pub fn common_relative(panes: &[Pane; 2]) -> Option<PathBuf> {
    let a = relative_position(&panes[0]);
    let b = relative_position(&panes[1]);
    (a == b).then_some(a)
}

/// Resolve a name selected in one pane into the equivalent path in the other.
///
/// Used by union view, where the row under the cursor may exist on only one
/// side: the other pane still needs a path to ghost at.
///
/// `None` only where there is genuinely no such path: the other pane would
/// have to climb above its own filesystem root to get there.
pub fn counterpart_path(from: &Pane, to: &Pane, name: &str) -> Option<PathBuf> {
    let relative = relative_position(from);
    Some(resolve(&to.sync_root, &relative)?.join(name))
}

/// Whether `path` is inside `root`.
pub fn within(root: &Path, path: &Path) -> bool {
    path.strip_prefix(root).is_ok()
}

#[cfg(test)]
mod tests {
    use std::fs;

    use tempfile::{tempdir, TempDir};

    use super::*;
    use crate::{config::Config, vfs::LocalFs};

    /// Two local trees, deliberately asymmetric -- the case termscp handles
    /// badly:
    ///
    /// ```text
    /// left/                 right/
    ///   src/                  src/
    ///     api/                  api/
    ///                           web/          <- right only
    ///                         docs/           <- right only
    ///   notes/                              <- left only
    /// ```
    fn trees() -> (TempDir, [Pane; 2]) {
        let dir = tempdir().unwrap();
        let left = dir.path().join("left");
        let right = dir.path().join("right");

        for path in [
            left.join("src/api"),
            left.join("notes"),
            right.join("src/api"),
            right.join("src/web"),
            right.join("docs"),
        ] {
            fs::create_dir_all(path).unwrap();
        }

        let config = Config::default();
        let panes = [
            Pane::new(Box::new(LocalFs::new()), left, &config),
            Pane::new(Box::new(LocalFs::new()), right, &config),
        ];
        (dir, panes)
    }

    fn enter(pane: &mut Pane, name: &str) {
        let index = pane
            .entries()
            .iter()
            .position(|e| e.name == name)
            .unwrap_or_else(|| panic!("{name} is not in the listing"));
        for _ in 0..index {
            pane.move_cursor(1);
        }
        pane.enter_selected()
            .unwrap_or_else(|| panic!("could not enter {name}"));
    }

    #[test]
    fn the_follower_matches_the_relative_path_not_the_absolute_one() {
        let (_dir, mut panes) = trees();
        anchor_both(&mut panes);

        let [left, right] = &mut panes;
        enter(left, "src");
        let result = follow(left, right, OnMissing::Ghost);

        assert!(matches!(result, Followed::Moved(_)));
        assert!(right.path().ends_with("right/src"));
        assert!(in_step(&panes));
    }

    #[test]
    fn descending_two_levels_stays_in_step() {
        let (_dir, mut panes) = trees();
        anchor_both(&mut panes);

        let [left, right] = &mut panes;
        enter(left, "src");
        follow(left, right, OnMissing::Ghost);
        enter(left, "api");
        follow(left, right, OnMissing::Ghost);

        assert!(right.path().ends_with("right/src/api"));
        assert_eq!(common_relative(&panes).unwrap(), Path::new("src/api"));
    }

    /// The case this module exists for: the leader enters a directory the
    /// follower does not have. The follower must ghost rather than stop.
    #[test]
    fn a_missing_counterpart_ghosts_instead_of_stopping() {
        let (_dir, mut panes) = trees();
        anchor_both(&mut panes);

        let [left, right] = &mut panes;
        enter(right, "docs"); // right-only

        let result = follow(right, left, OnMissing::Ghost);

        assert!(matches!(result, Followed::Ghosted(_)));
        assert!(left.is_ghost());
        assert!(left.path().ends_with("left/docs"));
        assert!(left.is_empty(), "a ghost pane shows no entries");
    }

    /// And the payoff: going back up re-couples the panes with no
    /// intervention. This is what a follower holding a *real* path cannot do.
    #[test]
    fn backing_out_of_a_ghost_recouples_the_panes() {
        let (_dir, mut panes) = trees();
        anchor_both(&mut panes);

        let [left, right] = &mut panes;
        enter(right, "docs");
        follow(right, left, OnMissing::Ghost);
        assert!(left.is_ghost());

        right.parent().unwrap();
        let result = follow(right, left, OnMissing::Ghost);

        assert!(matches!(result, Followed::Moved(_)));
        assert!(!left.is_ghost(), "the panes should be coupled again");
        assert!(left.path().ends_with("left"));
        assert!(in_step(&panes));
    }

    /// Ghosting survives going *deeper* into a tree the follower does not
    /// have at all, and still unwinds correctly.
    #[test]
    fn nested_ghosts_unwind_one_level_at_a_time() {
        let (_dir, mut panes) = trees();
        anchor_both(&mut panes);

        let [left, right] = &mut panes;
        enter(right, "src");
        follow(right, left, OnMissing::Ghost);
        enter(right, "web"); // right-only, two levels down
        follow(right, left, OnMissing::Ghost);

        assert!(left.is_ghost());
        assert!(left.path().ends_with("left/src/web"));

        right.parent().unwrap();
        follow(right, left, OnMissing::Ghost);

        assert!(!left.is_ghost());
        assert!(left.path().ends_with("left/src"));
    }

    #[test]
    fn stay_leaves_the_follower_put_and_reports_a_desync() {
        let (_dir, mut panes) = trees();
        anchor_both(&mut panes);

        let [left, right] = &mut panes;
        let before = left.path().to_path_buf();
        enter(right, "docs");

        let result = follow(right, left, OnMissing::Stay);

        assert_eq!(result, Followed::Desynced);
        assert_eq!(left.path(), before);
        assert!(!in_step(&panes));
    }

    #[test]
    fn create_makes_the_missing_directory() {
        let (_dir, mut panes) = trees();
        anchor_both(&mut panes);

        let [left, right] = &mut panes;
        enter(right, "docs");

        let result = follow(right, left, OnMissing::Create);

        assert!(matches!(result, Followed::Created(_)));
        assert!(!left.is_ghost());
        assert!(left.real_path().is_dir());
        assert!(left.path().ends_with("left/docs"));
    }

    #[test]
    fn ask_defers_to_the_caller_without_touching_anything() {
        let (_dir, mut panes) = trees();
        anchor_both(&mut panes);

        let [left, right] = &mut panes;
        enter(right, "docs");

        let result = follow(right, left, OnMissing::Ask);

        match result {
            Followed::NeedsPermission(path) => assert!(path.ends_with("left/docs")),
            other => panic!("expected NeedsPermission, got {other:?}"),
        }
        assert!(!left.is_ghost(), "asking must not change anything yet");
        assert!(!left.path().join("docs").exists());
    }

    /// Stepping above the anchor takes the follower up with it, and must not
    /// destroy the pairing.
    ///
    /// The reported case: a local pane paired with a remote's `/private`,
    /// backed out one level, and a remote pane left sitting inside `private/`
    /// while the local one was two directories away. Going up is the one
    /// relative move both sides can always make.
    #[test]
    fn leaving_the_anchor_takes_the_follower_up_too() {
        let (_dir, mut panes) = trees();
        anchor_both(&mut panes);

        let [left, right] = &mut panes;
        let left_anchor = left.sync_root.clone();
        let right_anchor = right.sync_root.clone();
        let right_parent = right.path().parent().unwrap().to_path_buf();

        left.parent().unwrap();
        let result = follow(left, right, OnMissing::Ghost);

        assert_eq!(result, Followed::Moved(right_parent.clone()));
        assert_eq!(right.path(), right_parent);
        assert_eq!(left.sync_root, left_anchor, "the pairing must survive");
        assert_eq!(right.sync_root, right_anchor);
    }

    /// Two panes that climbed out of the paired root together are in step.
    ///
    /// The reported case, and the status bar is where it showed: a local pane
    /// and a remote both standing in `www/` one level above their anchors,
    /// moving together, listing the same names -- badged `SYNC ⚠`, which
    /// claims the panes have come apart. The test behind the badge stripped
    /// the anchor off each path and required both to succeed, and no pane
    /// above its own anchor can answer that.
    #[test]
    fn panes_that_climbed_out_of_the_root_together_are_in_step() {
        let (_dir, mut panes) = trees();
        anchor_both(&mut panes);

        {
            let [left, right] = &mut panes;
            left.parent().unwrap();
            assert!(matches!(
                follow(left, right, OnMissing::Ghost),
                Followed::Moved(_)
            ));
        }

        assert!(
            in_step(&panes),
            "both panes are one level above their roots"
        );
        assert_eq!(common_relative(&panes).unwrap(), Path::new(".."));

        // And down into a directory above the roots, which is where the two
        // sides are matched by name -- `www` in the report.
        fs::create_dir(_dir.path().join("shared")).unwrap();
        {
            let [left, right] = &mut panes;
            left.reload();
            enter(left, "shared");
            assert!(matches!(
                follow(left, right, OnMissing::Ghost),
                Followed::Moved(_)
            ));
            assert_eq!(right.path(), _dir.path().join("shared"));
        }

        assert!(in_step(&panes), "still moving together, still in step");
        assert_eq!(common_relative(&panes).unwrap(), Path::new("../shared"));
    }

    /// Up past the follower's own root is the one ascent with no answer.
    #[test]
    fn climbing_past_the_followers_root_holds_rather_than_clamping() {
        let (_dir, mut panes) = trees();
        anchor_both(&mut panes);

        let [left, right] = &mut panes;

        // Stand the follower at the top of its side, with the leader's anchor
        // still deep enough to climb out of.
        right.sync_root = PathBuf::from("/");
        right.navigate_to(PathBuf::from("/"));
        let right_was = right.path().to_path_buf();

        left.parent().unwrap();
        let result = follow(left, right, OnMissing::Ghost);

        assert_eq!(result, Followed::OutsideRoot);
        assert_eq!(right.path(), right_was, "the follower holds its place");
        assert_eq!(
            right.sync_root,
            PathBuf::from("/"),
            "and keeps its pairing, so coming back down re-couples"
        );
    }

    /// The reported bug, as a regression test.
    ///
    /// Back out of the paired root and walk straight back into it. The two
    /// roots have *different names* here -- `left` pairs with `right` -- which
    /// is what made the old re-anchoring behaviour destructive: after it, the
    /// follower was asked for `right/left`, which does not exist, and the
    /// panes could not be re-coupled without reopening the bookmark.
    #[test]
    fn backing_out_of_the_root_and_returning_recouples() {
        let (_dir, mut panes) = trees();
        anchor_both(&mut panes);

        let [left, right] = &mut panes;
        let root_name = left
            .path()
            .file_name()
            .unwrap()
            .to_string_lossy()
            .into_owned();

        // Out of the paired root, which takes the follower up too...
        left.parent().unwrap();
        assert!(matches!(
            follow(left, right, OnMissing::Ghost),
            Followed::Moved(_)
        ));

        // ...and back into it.
        enter(left, &root_name);
        let result = follow(left, right, OnMissing::Ghost);

        assert!(
            matches!(result, Followed::Moved(_)),
            "returning to the root must re-couple, got {result:?}"
        );
        assert!(!right.is_ghost(), "the follower must not be stranded");
        assert!(
            right.path().ends_with("right"),
            "the follower belongs at its own root, not at right/{root_name}: {}",
            right.path().display()
        );
        assert!(in_step(&panes));
    }

    /// And descending again after the excursion still maps correctly, which
    /// is the part that silently pointed at a sibling before.
    #[test]
    fn descending_after_an_excursion_maps_to_the_right_directory() {
        let (_dir, mut panes) = trees();
        anchor_both(&mut panes);

        let [left, right] = &mut panes;
        let root_name = left
            .path()
            .file_name()
            .unwrap()
            .to_string_lossy()
            .into_owned();

        left.parent().unwrap();
        follow(left, right, OnMissing::Ghost);
        enter(left, &root_name);
        follow(left, right, OnMissing::Ghost);

        enter(left, "src");
        follow(left, right, OnMissing::Ghost);

        assert!(
            right.path().ends_with("right/src"),
            "expected right/src, got {}",
            right.path().display()
        );
        assert_eq!(common_relative(&panes).unwrap(), Path::new("src"));
    }

    /// Toggling synchronized browsing is how you deliberately re-pair, now
    /// that a stray parent-key press no longer does it.
    #[test]
    fn anchoring_again_is_how_a_new_pairing_is_established() {
        let (_dir, mut panes) = trees();
        anchor_both(&mut panes);

        let [left, right] = &mut panes;
        left.parent().unwrap();
        follow(left, right, OnMissing::Ghost);

        anchor_both(&mut panes);

        assert_eq!(panes[0].sync_root, panes[0].path());
        assert_eq!(panes[1].sync_root, panes[1].path());
        assert!(in_step(&panes));
    }

    #[test]
    fn following_when_already_in_place_is_a_no_op() {
        let (_dir, mut panes) = trees();
        anchor_both(&mut panes);

        let [left, right] = &mut panes;
        let result = follow(left, right, OnMissing::Ghost);
        assert!(matches!(result, Followed::Moved(_)));
        assert!(in_step(&panes));
    }

    #[test]
    fn leader_policy_overrides_focus() {
        assert_eq!(leader_side(Leader::Focused, Side::Remote), Side::Remote);
        assert_eq!(leader_side(Leader::Local, Side::Remote), Side::Local);
        assert_eq!(leader_side(Leader::Remote, Side::Local), Side::Remote);
    }

    #[test]
    fn counterpart_path_maps_a_name_across_the_panes() {
        let (_dir, mut panes) = trees();
        anchor_both(&mut panes);

        let [left, right] = &mut panes;
        enter(left, "src");
        follow(left, right, OnMissing::Ghost);

        let path = counterpart_path(left, right, "web").unwrap();
        assert!(path.ends_with("right/src/web"));
    }
}
