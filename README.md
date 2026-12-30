# lazysync

> **Warning:** This is a beta release. It moves, overwrites and deletes files,
> and it may still do so when it shouldn't. Don't point it at data you don't
> have a backup of.

A dual-pane terminal file manager and sync tool. [termscp][termscp]'s feature
set, vim keys by default with every binding remappable, and a confirmation
window that shows you both sides of every overwrite — size and timestamp,
source and destination — before anything moves.

**Status: feature-complete against the plan.** Push, pull, mirror and two-way
bisync over the local filesystem, SFTP/SCP, FTP/FTPS, or any `rclone` remote
(which is how S3, WebDAV, B2 and Google Drive are reached). Transfers resume,
report progress, and can be paused. Watch a tree and sync what changes. Every
run is recorded.

Not there yet: inline diffs, checksum re-verification, and parallel transfers
— files move one at a time. `s3://`, `smb://` and `webdav://` are refused as
*native* protocols; use an rclone remote. See [`docs/PLAN.md`](docs/PLAN.md).

## Why not termscp

termscp is good and lazysync owes it most of its feature list. These are the
things that sent me to write another one:

- **Overwrites are a yes/no prompt.** lazysync builds a plan first and shows
  it as a table: both sides' size and mtime, the delta, and a red row whenever
  the destination is *newer* than the source — the case where a sync destroys
  work. The plan is the dry run; applying it is a separate keystroke.
- **Synchronized browsing desyncs permanently** the moment you enter a
  directory the other side doesn't have. lazysync tracks a path *relative to
  each pane's sync root* and keeps a ghost position for the missing side, so
  `..` re-couples the panes.
- **Bookmarks don't store the local path.** lazysync bookmarks store
  everything except the password — including the local working directory and a
  sync profile reference.
- **The connection form is on the main screen.** lazysync opens to the
  bookmark list; connection details live in the add/edit screen.
- **No advanced sync.** lazysync has a native sync engine, and can hand the
  transfer to `rsync` or `rclone` when you ask it to.

## Install

### Nix

```nix
{
  inputs.lazysync.url = "github:guttermonk/lazysync";

  environment.systemPackages = [ inputs.lazysync.packages.${system}.default ];
  # or, with the overlay:
  nixpkgs.overlays = [ inputs.lazysync.overlays.default ];
}
```

#### home-manager

```nix
{
  imports = [ inputs.lazysync.homeManagerModules.lazysync ];

  programs.lazysync = {
    enable = true;
    settings = {
      show_hidden = false;
      sync_browse.enabled = true;
      profiles.deploy = {
        mode = "push";
        exclude = [ "/target/" "*.log" ];
      };
    };
  };
}
```

`settings` becomes `config.toml`, which lazysync only ever reads.

There is also a `bookmarks` option, **off by default**. lazysync *writes*
`bookmarks.toml` from the UI, and home-manager points that file at the
read-only Nix store — so declaring your connections means the editor has
nowhere to save. lazysync says so rather than appearing to work. Never put a
password in it; the Nix store is world-readable.

#### Overriding the package

Use `.override`, not by copying files over the result — the store is read-only
and anything copied in is clobbered on the next update:

```nix
inputs.lazysync.packages.${system}.default.override {
  syncBackends = [ pkgs.rsync pkgs.rclone ];
}
```

### Cargo

```sh
cargo install --locked --git https://github.com/guttermonk/lazysync
```

`rsync` is an optional executor. `rclone` is optional too, but `rclone://`
remotes need it — which is how S3, WebDAV, B2 and Google Drive are reached.

## Usage

```sh
lazysync                              # the saved connections
lazysync open www-prod                # open one by name
lazysync sftp://user@host/srv/www     # connect directly
lazysync rclone://gdrive/Documents    # any remote in your rclone.conf
lazysync /mnt/backup/proj             # the working directory against that
lazysync ~/proj /mnt/backup/proj      # one directory in each pane
lazysync keys --mode browser          # dump the resolved keymap
lazysync config                       # dump the resolved config as TOML

lazysync sync deploy ~/proj /mnt/backup --dry-run   # print a plan, move nothing
lazysync sync deploy ~/proj /mnt/backup --yes       # headless, for cron
```

### Keys

These are the **defaults**. Every one is remappable, and `lazysync keys`
prints what yours resolve to — which is also what every on-screen hint is
generated from, so the footers follow your config rather than this page.

| Where | Keys |
| --- | --- |
| Connection list | `enter` open · `n` add · `e` edit · `dd` delete · `/` filter |
| Browser | `h` `j` `k` `l` navigate · `tab` other pane · `/` search · `space` mark · `o` sort · `c` connections · `?` help · `q` quit |
| Toggles | `S` synchronized browsing · `u` union view · `.` hidden files |
| Sync | `sp` push · `sl` pull · `sm` mirror push · `sb` bisync · `ss` profile · `sw` watch · `sL` audit log |
| Archives | `sa` archive this tree · `sA` the archive list |
| In the archive list | `enter` or `l` restore · `X` restore exactly (deletes) · `r` note · `dd` delete · `h` back |
| Files | `e` edit · `a` new file · `A` new directory · `r` rename · `dd` delete · `p` permissions |
| On a file | `enter` default sync · `shift+enter` or `gx` open externally |

The connection list always ends with a built-in **Local transfer** entry,
which opens two local panes — syncing `~/photos` to a mounted backup drive
needs no server. It cannot be deleted and is never written to your
`bookmarks.toml`.

That entry opens both panes at `$HOME`, so a pair you sync often is worth
saving instead: `n`, then cycle **Protocol** to `local` and fill in the two
paths. The rows that say how to reach a server — host, port, username, auth,
key file — are dimmed and skipped, because there is nothing to reach, and the
path rows are captioned `Left path` and `Right path` rather than claiming one
side is remote. It behaves like any other bookmark from there: a sync profile,
`Enter syncs`, synchronized browsing, and zide auto-open all work, and the
name `Local transfer` is refused because the built-in one owns it.

Each pane is labelled with the backend it is actually showing — `local`,
`sftp`, `ftp`, `rclone` — so a pane never claims to be somewhere it isn't.

## Syncing

### Which sync key does what

| Key | Direction | What it deletes |
| --- | --- | --- |
| `sp` | local → remote | nothing |
| `sl` | remote → local | nothing |
| `sm` | local → remote | whatever the remote has and the local tree does not |
| `sb` | both ways | a file deleted on either side, on the other — once a snapshot exists |
| `ss` | whatever the connection's profile says | — |

`sm` and `sb` are the pair worth care. A **mirror** is one-way and has a
source of truth: run it the day you forgot which pane you were in and it
removes the files you meant to fetch. A **two-way sync** has none — each
side's changes travel to the other, and a stored snapshot is what
distinguishes "created over there" from "deleted over here".

The name follows the convention the rest of the field uses — `robocopy /MIR`,
`lftp mirror`, FreeFileSync's Mirror, `rclone sync` — all of which are one-way
and all of which delete what the source does not have. If "mirror" reads to
you as *both ways*, the key you want is `sb`. The key bar says `mirror push`
rather than `mirror` for exactly that reason: it was the one sync label that
named no direction, between two that did.

Both open the same plan, and both route deletions to `.lazysync-backup/`
unless you say otherwise.

`ss` and `sw` need a `[profiles.<name>]` named in the connection's `Sync
profile` field. Without one they say so and are not offered in the key bar.
Every other sync key works against whatever two directories are open.

Planning walks both trees, which over a network takes as long as the network
does. **It runs on a worker thread**, so the browser underneath keeps drawing
and `q` keeps working however slow or silent the server is; the status line
counts directories as they land and names the key that stops it. A stopped
scan opens no window, because half a tree is not a plan you could review.

**Stopping takes one press and finishes within five seconds.** The press
stops the walk beginning any further directory, which between listings is
instant. It cannot interrupt a listing already in flight — that is a blocking
read on a socket, and only the server answering or the stall timeout ends it —
so the line changes to `stopping … giving up in 4s` and counts down. When it
reaches zero lazysync stops waiting for the walk whether or not it ever
agreed: the walk is let go, its sessions close when it finally returns, and
the panes get fresh ones. Pressing again skips the countdown. A stop that
depends on the thing being stopped agreeing to it is not a stop.

Against two local directories the walk is inline — `read_dir` cannot block on
a network, and a thread to save nothing is a worse trade than the frame of
latency it costs.

### A listing that keeps up with the disk

A local pane watches the directory it is standing on, so a file saved in an
editor in another window shows its new size and time without a keystroke. The
watch follows the pane as it navigates, is one directory deep rather than a
whole tree, and batches a burst of writes into one re-read.

Remote panes are not watched — "has this changed" is free over inotify and a
round trip over a network, so the remote side keeps its listing until
something re-reads it: a navigation, a sync, or `ctrl+r`. A plan never uses
what is on screen; `sp` lists both sides fresh, so a stale row cannot become
a wrong transfer.

### Marks scope the sync

`space` marks a row. With anything marked in the pane files are being sent
*from*, a sync plans only those names — including a mirror's deletions, so
marking one file and pressing `sm` will not plan the removal of everything
else. The window says `3 marked items only`, so a narrow plan can never be
mistaken for a complete one.

### Enter on a file

`Enter` on a directory enters it. On a file it runs the connection's
**default sync** on that file — or on the marked files, if any are marked.

Set it in the connection editor's `Enter syncs` row (`off`, `push`, `pull`,
`mirror-push`, `mirror-pull`, `bisync`), or in `bookmarks.toml`:

```toml
default_sync = "push"
```

**It is `off` until you set it.** Enter is the key people press without having
decided to, and a default that transferred files would make the most
reflexive keystroke in the program the one that writes to a server. With no
setting of its own, a connection falls back to the mode of its sync profile.

A `bisync` default is **refused for a selection** rather than run unnarrowed:
a two-way sync compares both whole trees against a snapshot, so it cannot be
scoped to one file, and the alternative is pressing Enter on one row and
syncing both trees. Use `sb` when you mean that.

### Opening a file

`shift+enter` hands the selected file to your desktop's handler — `xdg-open`,
`open` on macOS, `start` on Windows.

**`gx` does the same and always works.** Most terminals send Shift+Enter as a
plain Enter; only those speaking the kitty keyboard protocol distinguish them.
A key that opens a file on some terminals and *syncs* one on the rest is worse
than no key, so both are bound.

A **remote** file is fetched to a `0700` scratch directory first and handed
over from there. The copy cannot be deleted when the call returns —
`xdg-open` hands off and exits while the viewer goes on reading — so it is
kept until lazysync quits. One directory per open, gone on exit.
`[editor] max_bytes` caps what will be fetched, since the download happens
before anything appears.

**That copy is read-only, and the distinction matters.** A desktop handler
is never waited for, so nothing you do in it comes back — and plenty of
people have an *editor* registered for text (`text/plain` → Zed,
`text/markdown` → marktext). Typing into one and saving would lose the work
when lazysync exits. The copy refuses the write instead, which puts the
warning in the program you are actually looking at.

If you want to change a remote file, that is `e` — it waits for the editor
and uploads what you saved. `gx` is for looking.

The handler is launched detached with no terminal, so this is for GUI
applications; a terminal-based handler fails visibly rather than drawing
over the UI.

### The confirmation window

`sp` transfers nothing. It builds a plan and shows it:

```
 Sync  ~/proj  →  box:/srv/www
 compare: size+mtime  tolerance: 2s  deletions move to .lazysync-backup/
 the remote cannot set timestamps, so the next sync will see these as changed
┌──────────────────────────────────────────────────────────────────────────────────────────┐
│   file                      local                     remote                    change   │
│▾  Create (1)                                                                             │
│     + src/main.rs            11 B  2026-10-24 14:14       —                     +11 B    │
│▾  Overwrite (2)                                                                          │
│     ↓ config.toml             5 B  2026-09-02 16:30     5 B  2026-10-23 19:02   DESTINATION IS NEWER │
│     ↑ index.html             11 B  2026-10-24 13:02     5 B  2026-10-21 14:14   +6 B     │
│▾  Delete (1)                                                                             │
│     ✗ obsolete.txt              —                       8 B  2026-10-24 18:22   not on the source    │
│▸  Skipped, identical (1)                                                                 │
└──────────────────────────────────────────────────────────────────────────────────────────┘
 3 ops · 27 B out · 1 unchanged · 1 would overwrite NEWER data
 DESTINATION IS NEWER
```

Both sides' size and timestamp on every row, so "overwrite" is never an
abstract word. A **newer destination is red** — the one outcome of a sync that
destroys work. `space` excludes a row and the totals recompute immediately.
The plan *is* the dry run: `y` applies exactly these rows and nothing else has
a path to the executor.

**The columns are labelled, and they are named by pane.** `local` and `remote`
rather than source and destination: a bisync carries rows going both ways, so
naming them by role would have the same column mean different things on
different lines.

**Times are shown in your timezone**, on both sides and everywhere else —
panes, plan, audit log. They are *stored and compared* in UTC, because a
comparison between two backends has to be on one clock and FTP reports UTC,
but showing it made every local file wrong by your offset: a file saved at
18:25 read as `00:12` the next day.

**A file judged identical can be sent anyway.** Put the cursor on a row in
*Skipped, identical* and press `space`: it moves to *Overwrite*, marked
`forced`, with the reason it was skipped still under the cursor. Another
`space` puts it back. This is for the case where the comparison is weaker than
the question — over FTP it degrades to size alone, because the protocol cannot
set a timestamp, so an edit that leaves the byte count unchanged is invisible
to it. And if you mark a file, press `sp` and there is nothing to do, the
window opens on that row rather than answering in the status line: you marked
it for a reason, and "already in sync" with no way to disagree is a dead end.

**A plan built from marks never folds its identical list** either, whatever
`confirm.fold_skipped` says. That setting is for keeping two hundred `=` rows
out of the way of the destructive part of a plan; a scoped plan has no such
list, and the row behind the fold is the file you marked and are asking
about.

**What a backend cannot carry over is said once, above the rows.** FTP cannot
set a timestamp and S3 has no mode bits — properties of the destination, not
of any one file, so repeating them per row spent the width on the same
sentence over and over. Anything that genuinely belongs to a single row — a
symlink, a type clash — is marked `⚠` on it and spelled out in full under the
cursor, where there is room to finish the sentence.

Deletions move to `.lazysync-backup/` by default rather than vanishing, and a
mirror that would empty the destination is refused outright.

**A dropped session stops the run rather than failing every row in it.** If
the connection dies part way through applying a plan, the rows after it would
all fail the same way — so the queue stops at the first one, and the screen
says `the connection dropped — N not attempted; run it again once it is back`
instead of listing a hundred and fifty identical failures. The rows nobody
tried are not reported as failures, because nothing was tried.

**A listing that failed is never read as an empty directory.** A destination
directory lazysync could not list is reported under the plan and its contents
are not planned at all — because "I could not see what is there" and "there is
nothing there" produce the same rows otherwise, and those rows are a creation
for every file in it. And if the *session* drops mid-walk, planning stops
there and says so rather than asking a dead socket about the rest of the tree:
every one of those answers fails, and a plan built from them would offer to
upload a tree that is already on the server.

### Two-way sync

`sb` syncs both ways in one pass; the header shows `⇄` and rows point in
whichever direction the file moved. Two things to know before using it:

- **The first bisync of a pair never deletes.** Two-way sync needs to know
  what the trees looked like *last time*, because "here on the left, missing
  on the right" has two readings that call for opposite actions. lazysync
  keeps a snapshot per pair under `$XDG_STATE_HOME/lazysync/bisync/` — not
  inside the synced tree, where it would conflict with itself every run. With
  no snapshot there is no evidence of a deletion, so both sides simply gain
  what they are missing.
- **When both sides changed, lazysync will not guess.** The row becomes a
  conflict and the whole plan refuses to run until you settle it: `L` keeps
  local, `R` remote, `B` both, `X` leaves it for next time. Picking the newer
  file automatically discards an edit silently, and "newer" is a claim about
  two clocks that may disagree by more than the edits do.

`B` keeps the local version at the original name on *both* sides and renames
the displaced copy with `safety.conflict_suffix`. Leaving each side its own
version under the original name would mean the pair never converges.

Bisync is interactive-only: `lazysync sync` refuses a bisync profile rather
than resolving conflicts on its own.

### Transfers

`y` hands the plan to a queue and shows per-file and overall progress with
throughput and ETA; it does not block. `p` pauses between chunks, `esc`
cancels. A cancelled file leaves its partial behind when `transfer.resume` is
on. Files stream in 256 KiB chunks, so a 4 GB file costs 256 KiB of memory.

`transfer.parallel` and `transfer.bandwidth_limit` are in the schema and **not
yet honoured** — transfers are sequential and uncapped.

Two safety rails apply to every run: deletions move to `.lazysync-backup/`
rather than vanishing, and `safety.max_delete_fraction` /
`safety.max_delete_files` abort a sync that would delete more than you
plausibly meant — which is what a sync root with a typo in it looks like.

### Files that must never be written

`safety.protect` is a list of gitignore-syntax patterns that no plan may
write to or delete:

```toml
[safety]
protect = [".htaccess", "robots.txt", "**/bootstrap*.php", "*.env"]
```

For the files two trees differ in **on purpose** — a document root's
`.htaccess`, credentials, a bootstrap that points at the right database.
Matched against the path relative to the sync roots, so one pattern protects
the file in whichever tree a plan would write to, in either direction.
**Deletions count**: a mirror removing the destination's `.htaccess` is
exactly as bad as overwriting it, and looks less like an accident afterwards.

A protected row is **shown, marked `!`, and excluded** — and stays excluded.
`space`, `a`, `i` and `o` all decline to include one and say which pattern
holds it. That is the difference from a profile's `exclude`, which is the
other way to keep a file out of a sync:

| | `profiles.<name>.exclude` | `safety.protect` |
| --- | --- | --- |
| The file in the plan | never walked, invisible | shown, marked, refused |
| When it applies | only with that profile selected | every plan, every screen, including cron |
| What it is for | what the other side should not receive | what must never be overwritten |

The header says `protected: 4 patterns, 1 matched` whenever any are
configured — both numbers, because "nothing matched" and "nothing is
guarding this" otherwise look identical, and a protect list that silently
does nothing is the failure it exists to prevent. A pattern that will not
parse is refused at startup for the same reason, and a plan with nothing left
but protected rows is refused rather than reported as "nothing to do".

One row can be let through, for one plan, with **`P`** in the confirmation
window. It asks first — naming the file *and* the pattern, because "may I
write this one file" and "may I stop protecting credentials" get different
answers — and the row then carries a `P` in the gutter instead of a `!`, the
header reads `protected: 4 patterns, 1 matched, 1 overridden`, and the run's
audit entry leads with `overrode safety.protect: www/.htaccess (*.htaccess)`.
Pressing `P` again puts the rail back, with no question, because that
direction is the safe one.

It exists because the alternative is worse. A list with no exception means
the way past it is editing `config.toml`, and the habit that forms is
"disable protect when it is inconvenient" — which is one edit away from
forgetting to put it back. An override is one row, one plan, and a line in the
log.

A connection can add patterns of its own, in the form's **Protect** row or as
`protect` in `bookmarks.toml`:

```toml
[[bookmark]]
name = "www-prod"
# ...
protect = ["www/.htaccess", "www/robots.txt"]
```

They are **added** to `safety.protect` while that connection is open, never
substituted for it, so a per-connection list cannot lower the floor — and
they go away when the connection closes, so they can never quietly exclude
rows from a plan they have nothing to do with. Use them for what is true of
one pairing rather than of the whole machine: a document root's `.htaccess`
belongs to the connection that deploys a document root, and `config.toml`
should not have to know which bookmark that is.

### Filters and profiles

A `[profiles.<name>]` bundles a direction with exclude rules, and a bookmark's
`sync_profile` points at one:

```toml
[profiles.deploy]
mode = "push"
exclude = ["/target/", "*.log", ".git/"]
respect_gitignore = true
```

Rules are gitignore syntax — `name`, `name/`, `/name`, `*`, `**`, `?`, and `!`
to re-include. Character classes aren't supported, and a pattern using one is
an error rather than a literal: a filter that silently does nothing is how
`target/` ends up on a web server.

### Delegating to rsync or rclone

```toml
[profiles.deploy]
executor = "rsync"      # "auto" | "native" | "rsync" | "rclone"
```

**`auto` means the native engine.** That is not what the name suggests, so:
a delegated transfer gives up three things —

- the destination is no longer re-checked immediately before it is written, so
  a file that changed *after* you reviewed the plan is overwritten;
- progress and cancellation become one aggregate line rather than per file;
- a conflict resolved "keep both" loses its displaced copy.

Those may be a fair trade for rsync's delta transfer on a large file. They are
not a fair trade to make *silently*, under a setting promising "the best
available" — so you get them by naming the tool. (Keep-both is refused even
then: that one is data loss rather than a trade.)

A delegated tool is a **transport, not a planner**. It gets the exact list of
paths the plan contains, with the flags that stop it deciding anything for
itself. Deletions always stay with the native engine, so the backup directory
and delete limits keep working.

### Watching a tree

```toml
[profiles.notes]
mode = "push"
watch = "batch"         # "off" | "batch" | "auto"
debounce_ms = 2000
```

`sw` starts and stops it, on whatever local directory the left pane is
showing. It needs a profile with `watch` set, because `auto` syncs without
confirming and that is not something a keystroke should be able to turn on by
itself.

Changes are collected until the tree is quiet for `debounce_ms`, then `batch`
opens one plan and `auto` applies without asking. The batch decides *when* to
sync, never what — the planner walks the trees as usual, because syncing only
the paths that fired events would miss whatever inotify dropped.

### The audit log

`sL` shows what previous runs actually did — newest first, failures first
within a run. Refusals are recorded too: a safety rail stopping a sync is
worth knowing about, and otherwise the only evidence is that nothing happened.

It lives at `$XDG_STATE_HOME/lazysync/audit.jsonl`, one JSON object per line,
so `jq` works on it. Runs nobody reviewed — `--yes` from cron, or watch mode's
`auto` — are marked `unattended`.

The `compare:` in a plan header is the rule *actually* used, not the one
configured. Against a destination that cannot keep a modification time — FTP,
whose `MFMT` is not part of the base protocol — `size+mtime` drops to `size`
and rows read `same size, times not kept`. Comparing timestamps there would
call the whole tree changed on every run; size alone lets a same-size edit
slip through.

**Between two trees maintained independently, an mtime is not evidence.** A
sandbox and the site it deploys to share no timeline, so two files can differ
in content while agreeing on size and landing in the same second — and
`size+mtime` then calls them identical and leaves the file out of the plan
entirely. `compare.method = "checksum"` reads both sides and compares SHA-256
digests, which is the answer for that case:

```toml
[compare]
method = "checksum"
```

Honoured between two local trees. Against a remote it degrades to
`size+mtime` and the plan carries the reason, because hashing there means
downloading the tree you were about to upload *to*, in full, before anything
moves. Only same-size pairs are read — a size difference is already
conclusive — and the cost on a 211 MB, 2605-file document root is 19 ms by
size+mtime against 6.8 seconds by checksum. A file that cannot be read falls
back to the timestamp comparison, and the plan says once that some rows did.

### Archives

An **archive** is a tree as it was at a moment, with a note saying why. `sa`
takes one of the focused pane's tree and asks for the note; `sA` lists what is
kept.

The note is asked for **on the archive screen**, in a box the width of the
terminal with the existing archives listed above it — because what you called
the last one is the best guide to what to call this one, and because a status
line is one row that does not scroll. A note longer than the box scrolls with
the caret rather than disappearing off the edge. Esc there takes the question
away and leaves the tree unarchived; the answer leaves you on the list with
the new archive selected.

It is a third thing, and the word is doing work, because lazysync already has
two that sound like it:

| Word | What it is | Lifetime | Restorable |
| --- | --- | --- | --- |
| backup | what one plan displaced (`safety.backup_dir`) | until the next run over that tree | by hand, out of the directory |
| snapshot | what both sides of a bisync last agreed on | until the next bisync | no — it is not file content |
| archive | a tree at a moment, annotated | until you delete it | yes, through the confirmation window |

And none of the four sync keys is this either: `sp`, `sl`, `sm` and `sb` all
move one tree toward another tree.

In the list, `enter` plans a restore, `X` plans one that also deletes, `r`
corrects the note and `dd` removes the archive. The note is editable on
purpose — encoding it in a directory name, which is what you do without this,
makes a typo a rename.

**Both restores are plans**, so they land in the confirmation window with
every overwrite shown against both sides' size and mtime, a destination newer
than the archive in red, `safety`'s refusals in force and deletions going to
`backup_dir`. `enter` overwrites and deletes nothing; `X` makes the tree
*identical* to the archive, deletions included, which is why it is a capital.
A restore opens the archive in the right-hand pane and moves the left one to
the tree the archive recorded — not to wherever you were browsing — so both
sides of what is about to happen are on screen.

**Unchanged files are hardlinked to the previous archive**, so thirteen
archives of one site cost one tree plus the differences, and a file that never
changes costs one inode for ever. Three things follow, and all three are
stated rather than left to be discovered:

- The granularity is a file. A 200 MB video with one byte changed costs 200 MB
  again.
- `archive.dir` and the tree must share a filesystem. Across mounts the link
  fails and the archive costs a full copy; lazysync says so at the time and
  records it in the archive, because silently not deduplicating is the one
  failure this feature would hide.
- A shared file is the same file in every archive holding it, so anything that
  writes one *in place* writes it in all of them. lazysync's own writes rename
  rather than overwrite, which breaks the link instead of following it.
  `archive.read_only` takes the write bits off every copy and is **off by
  default**: a restore preserves the mode it reads, so archiving with it on
  returns a tree of `0444` files — recovered and uneditable.

Archives live under `$XDG_DATA_HOME/lazysync/archives`, one directory each,
holding `meta.json` and a `tree/`. `[archive] dir` moves that, and a
connection can override it with **Archive dir** in its form — for the one tree
worth keeping on a bigger disk while everything else stays in the default
store. The override applies while that connection is open, and **the list
reads every store any bookmark names**, open or not: a split store is only
safe if nothing can hide in it. The status line and the audit log both name
the full path an archive was written to, so "where did it go" is answerable
after the fact.

**The note is inside the archive**, which is the whole of why deleting one
cannot strand it: there is no index to rewrite and no sidecar to orphan.
Creating and deleting an archive are both recorded in the audit log, and a
restore is recorded as `restore from <id>` rather than as the pull it
mechanically is.

An archive that was stopped part way is marked `INCOMPLETE` and cannot be
restored. Half a tree is not a smaller archive, and offering it as a restore
point would invite restoring it over a whole one.

Remote panes are refused for now, by name: the store is local, so archiving an
`sftp` tree means downloading all of it on every archive. Pull first, then
archive the copy.

## Browsing

### Synchronized browsing

`S` couples the panes. Entering `src/api` on one side takes the other to its
own `src/api`, and scrolling one scrolls the other — which is what makes two
directories side by side a comparison.

**The cursor follows by name where both sides have it**, so the two highlighted
rows name the same file and are drawn on the same line. Where the name has no
counterpart it falls back to the row number, and a shorter directory stops at
its own last entry. This used to be by row number throughout, which looked
right only while the listings were identical: one extra entry near the top of
one side and every row below it was highlighted against something unrelated,
under a title saying both panes were on the same path.

**Going up works too, including out of the paired root.** Back out of a local
`…/private` paired with a server's `/private` and the other pane goes to `/`,
rather than sitting inside `private/` while you are two directories away. The
pairing is never moved by navigation, so walking back into the root puts each
pane on its own anchor again whatever the two are called. Above the roots the
correspondence is by name like everywhere else, so a directory only one side
has ghosts — and backing out of it re-couples. The only ascent with no answer
is one past the follower's own root; it holds there and says so.

For a whole listing lined up rather than a cursor, that is union view (`u`),
which merges both sides with `L`/`R`/`LR` markers and can show that a name
exists on one side only — the thing that makes a sparse local checkout
navigable against a full remote.

Only the leader pane propagates, and the wheel never leads.

### File operations

`e` opens a file in your editor, `a` creates an empty file, `A` a directory,
`r` renames, `dd` deletes, `p` changes permissions. They act on the **focused pane**, local or remote alike —
the same `Vfs` the sync engine uses.

Four rules worth knowing:

- **A name, not a path.** `a` then `../x` is refused rather than creating
  something one directory up. Nest by making the directory and entering it.
- **An existing name is refused** for both create and rename. POSIX `rename`
  replaces silently, and a file manager that loses a file because you typed a
  name already in use is not one you trust twice.
- **Delete asks first, and marks win over the cursor** — mark three things and
  `dd` means those three. Deleting a directory is recursive and the dialog
  says so, because it is the same keystroke as deleting one file.
- **Delete is a real delete.** Unlike a *sync's* deletions it does not move to
  `.lazysync-backup/`. The backup exists because a plan can remove files you
  never looked at individually; this one is the file under your cursor, named
  in a dialog that says `cannot be undone`.

`p` takes three or four octal digits and opens pre-filled with the current
mode, so the usual edit is one character. It is offered only where the backend
has permission bits — not on FTP or an rclone remote, which say so rather than
failing at the server.

### Editing a file

`e` opens the selected file in your editor — `$VISUAL`, then `$EDITOR`, or
`[editor] command` to override. A **remote** file is fetched first, edited
locally, and written back.

```toml
[editor]
command = []            # empty = $VISUAL, then $EDITOR
max_bytes = 10485760    # refuse anything larger; 0 disables
text_only = true        # a binary goes to the desktop handler instead
```

**A file that is not text is handed to the desktop**, not to your editor —
so `e` on a JPEG opens your image viewer rather than a screenful of binary
you might save back mangled. "Not text" means a NUL byte in the first 8000
bytes, which is the rule `git` uses; not an extension list, which would be
wrong about a `.log` full of protobuf and about a shell script with no
extension at all. Set `text_only = false` if your editor is one you *want*
binaries in.

**A remote file is fetched first**, into a `0700` scratch directory lazysync
removes when it exits — `xdg-open` returns as soon as it has handed off while
the viewer goes on reading, so the copy cannot be deleted when the call
returns. One directory per open, gone on quit.

The copy is **read-only**: a handler is never waited for, so nothing done in
it comes back, and a registered editor would otherwise lose your work
silently. To change a remote file, use `e` — see above.

- **A local file is edited in place.** Copying it to scratch and back would
  turn an edit into a replace, and inodes, hard links and anything watching
  the file would all see something that did not happen.
- **Nothing is uploaded unless the editor actually wrote.** Re-sending an
  identical file would give it a new mtime on the server and make the next
  sync think it had changed. Opening and quitting costs one download.
- **The server is re-checked immediately before the upload.** If somebody
  else wrote the file while you had it open, yours is not sent and it says
  so — the same discipline the native executor applies to every transfer.
- **The scratch copy is removed however the edit ends**, including when the
  upload is refused. It lives in a `0700` directory for the duration.
- The size limit is checked **before** the download, since the point of it is
  not spending the transfer.

Unlike `shift+enter`, which hands a file to the desktop and forgets it, this
one owns the terminal until the editor exits — so a terminal editor is the
normal case rather than the broken one.

### Connections

Saved connections live in `bookmarks.toml` and store everything except the
password — including the local working directory and a sync profile reference.
Opening one shows its *name* and, only if needed, a password prompt; host,
port, username and key path appear solely in the add/edit form. A password can
be kept in the OS keyring per connection, opt-in via `Remember password`. It
is saved only once a connection has actually worked, so the first open after
ticking the box still asks — and if a saved password is later refused,
lazysync asks whether to forget it and prompt again rather than clearing the
keyring on your behalf.

In that form every printable key is literal text, so the arrows carry the
editing: Left and Right move the caret on a text field and change the value on
a choice field, with Home, End, Delete and Backspace doing the obvious thing.
The same keys edit the one-line prompts — rename, new file, new directory,
chmod, search — and the password window.

**An idle session is kept alive**, and put back if it drops anyway:

```toml
[connection]
keepalive_secs = 60    # 0 turns it off
auto_reconnect = true
timeout_secs = 30      # 0 waits for ever
```

A remote pane doing nothing gets one `stat` a minute, which is comfortably
inside the usual 120–300 second server idle timeout and nothing next to a
directory listing. Nothing is sent while both panes are local, so lazysync
still blocks on input and wakes for nothing.

If the session has gone anyway, it is reopened and the pane keeps its
directory, cursor and marks — a reconnect you did not ask for has no business
moving your cursor.

**It is only ever silent when the credential can be had again without you**:
agent auth, key auth, or a password the connection chose to keep in the
keyring. A password typed once and deliberately not stored cannot be
replayed, and a password box appearing from a timer while you were reading
something else is worse than a message — so that case says so and leaves
reopening to you.

**A server that stops talking is given `timeout_secs` to start again**, and is
then reported rather than waited on. The timeout is a limit on *silence*, not
on how long an operation may take: a transfer that keeps delivering bytes can
run all day.

It matters most over FTP, which negotiates a second connection for every
listing and every transfer. A server can accept that connection and then never
speak on it — the handshake completes, so nothing looks wrong — and a read on
it waits for ever. A firewall that drops the passive port range while leaving
port 21 alone does exactly this, and so does an FTPS server whose data channel
will not negotiate TLS. The control connection is held to a more generous
multiple of the same figure, because a `226` arriving late is a slow server
finishing an upload rather than a dead socket, and failing it would report a
transfer that worked as one that did not.

**And a listing no longer happens on the thread that draws.** A pane with a
live session hands its backend to a worker thread, shows that it is listing,
and the screen goes on repainting — so a slow directory is something you watch
rather than something that freezes the application, and `q` still quits while
you wait. The rest of the keyboard is ignored until the backend is back, since
it is genuinely on another thread. A local pane skips all of this: `read_dir`
cannot hang on a network.

Host keys are verified against `~/.ssh/known_hosts` before any credential is
sent, because `remotefs-ssh`'s libssh2 backend does not check them at all. A
new host asks once, with a `SHA256:` fingerprint you can compare against
`ssh-keygen -lf`. A *changed* host key is refused outright rather than offered
as a prompt to click through.

`~/.ssh/config` is read, so a bookmark for a host you have already configured
picks up its `HostName`, `User`, `Port` and `IdentityFile`. Anything the
bookmark states itself wins. `Match` blocks are honoured, except for criteria
that would mean running a command to decide — `Match ... exec` is skipped
rather than executed. A config lazysync cannot make sense of is logged and
ignored: it can furnish a connection, never block one.

`ftps://` is *explicit* FTPS, verified against the webpki root store. There is
no accept-invalid-certificate option, deliberately: a session that trusted
anything would be worse than a plaintext one, because the scheme on screen
would say it was safe. Plain `ftp://` is never silently upgraded either.

**Plain FTP is refused by default.** It sends the password and every byte of
every file in the clear, so `connection.allow_insecure` is `false` out of the
box: `ftp` is not offered when adding a connection, and a bookmark that
already names it — hand-written, imported, or made before the setting existed
— is refused when you open it rather than only hidden from a menu. Set it to
`true` for a legacy server that speaks nothing else.

Nothing else is blocked, and the reasons are worth knowing: FTPS is TLS with
the certificate checked, SFTP and SCP are SSH with the host key checked
against `known_hosts`, and `rclone://` is whatever the named remote is —
lazysync cannot see inside `rclone.conf`, so a remote pointing at an `http://`
server is insecure and this setting cannot tell. S3, SMB and WebDAV are not
implemented; each has secure and insecure forms that the scheme alone does not
distinguish, so whoever implements one classifies it then.

## Configuration

`$XDG_CONFIG_HOME/lazysync/config.toml`. Every option is documented with its
default in [`config.example.toml`](config.example.toml); an empty file behaves
the same as that file, and an unknown key is a startup error rather than
silently ignored.

Bookmarks live separately in `bookmarks.toml`, because lazysync writes to them
from the UI and round-tripping a hand-commented file through a serializer
would eat the comments.

### Theme

```toml
[theme]
preset = "terminal"   # also: "catppuccin-mocha", "gruvbox-dark", "nord"
```

**`terminal` is the default and is not a palette.** Its `fg` and `bg` are
`Color::Reset` and the rest are the sixteen ANSI colours, so lazysync inherits
whatever your terminal already has — and a transparent or themed background
shows through. The named presets are for when you want lazysync to look the
same everywhere regardless.

Any individual colour can be overridden on top of a preset:

```toml
[theme.colors]
border_focused = "#fabd2f"
ghost = "dark-gray"      # one-sided rows in union view, and absent panes
danger = "bright-red"    # overwriting newer data with older
```

Values are hex (`"#89b4fa"` or `"0x89b4fa"`) or an ANSI name: `reset`,
`black`, `red`, `green`, `yellow`, `blue`, `magenta`, `cyan`, `gray`,
`dark-gray`, and `bright-red` through `bright-white`. An unknown slot or
colour name is an error naming it, not a silent fallback.

| Slot | Used for |
| --- | --- |
| `fg` `bg` | ordinary text and the background |
| `dim` | secondary text, and everything behind an open overlay |
| `border` `border_focused` | pane borders, unfocused and focused |
| `dir` `file` `symlink` `executable` | entries, by kind |
| `ghost` | one-sided union rows, absent panes, excluded plan rows |
| `marked` | marked rows, and the key column in `?` |
| `cursor_fg` `cursor_bg` | the selected row |
| `status_fg` `status_bg` | the status line |
| `accent` | answers to a keypress, the scan spinner, the password window, `?` headings |
| `ok` `warn` `danger` | success, caution, and anything that destroys work |

Two slots do more than their name suggests. `dim` is also what an overlay
dims the screen behind it to; `bg` is what that dimming restores cell
backgrounds to, which is why transparency survives on the `terminal` preset —
set a concrete `bg` and dimming will paint it.

### Mouse

On by default. **One click selects, a double click opens:**

| Where | One click | Double click |
| --- | --- | --- |
| A file pane | focus the pane, select the row | enter the directory |
| The connection list | select | open the connection |
| The connection form | focus the field | next value of a choice |
| The confirmation window | select the line | fold a section, include/exclude a row |
| The yes/no dialog | select the button | answer with it |

A double click never does anything the keyboard cannot — it runs the same
action the binding does, which is why a stray click cannot exclude a row from
a sync or spend a listing walking into a remote directory. The wheel scrolls
whatever is under the pointer and never changes focus.

```toml
mouse = true
```

One cost: while lazysync runs, the terminal hands it the mouse, so dragging to
select text selects nothing. Most terminals keep their own selection on
shift+drag; `mouse = false` gets it back unconditionally.

### Keybindings

Keymaps are per UI mode — `d` is delete in the browser and a literal `d` in a
text field. The modes are `bookmarks`, `browser`, `confirm`, `question`,
`form`, `prompt`, `help`, `queue`, `log` and `archives`. Within a mode there
are four tables, applied in this order:

| Table | Means | Resolves collisions by |
| --- | --- | --- |
| `base` | start from nothing but this | — (it *is* everything) |
| `set` | these actions get exactly these keys | **action** |
| `extra` | these keys get these actions | **key** |
| `unbind` | these keys do nothing | — (it only removes) |

`set` and `extra` are the pair worth understanding, because picking the wrong
one is quiet rather than loud:

```toml
[keys.browser]
# "move down is on e now" -- j stops moving down.
set = [["MoveDown", "e"]]

# "e also moves down" -- j still does too. Use this to ADD a key.
extra = [["MoveDown", "e"]]
```

`set` replaces the action's other keys, so list every one you want to keep —
**except the arrows, which are never retired.** Choosing between `j` and `e`
is a statement about a layout, and the arrows are not part of any layout: they
are what works for someone who has not learned yours. To drop one, say so:
`unbind = ["down"]` runs after `set`.

Giving one action several keys means several entries. An array is a *chord*,
not a list of alternatives:

```toml
set = [
    ["EnterDir", "o"],
    ["EnterDir", "enter"],      # o, or Enter
    ["SyncPush", ["s", "p"]],   # s THEN p
]
extra = [
    ["Refresh", { key = "r", mod = ["Ctrl"] }],
]
unbind = ["esc"]                # let zellij or tmux close its popup
```

`unbind` is prefix-based: `unbind = ["s"]` also removes the `sp`/`sl`/`sm`
chords, because otherwise `s` would still be swallowed while lazysync waited
to see whether a chord was coming.

**`[keys.all]` is every mode at once**, applied before each mode's own tables
so the specific always wins. It is for the thing people actually remap —
motion — which means the same in all nine list-shaped modes:

```toml
[keys.all]
set = [["MoveDown", "e"], ["MoveUp", "i"]]   # Colemak home row

[keys.browser]                                # only what is browser-specific
set = [["EnterDir", "o"], ["ParentDir", "n"]]
```

Without it the same two lines go in every mode you use, and a mode added by a
later version inherits nothing — which is how an archive screen ends up
ignoring a keymap that had been rebound everywhere else.

**It deliberately skips `prompt` and `form`**, where every printable key is
literal text: a shared `MoveDown = "e"` there would take a letter out of the
alphabet while you typed a filename. And `base` is refused in `[keys.all]` —
"start from nothing but this" applied to every mode would leave each one with
no keys for its own actions. lazysync says so at startup rather than booting
into a program with no `apply` key.

**Esc is never the only way out.** Every mode binds
 `ctrl+c` to cancel as
well, because a multiplexer can take Esc before lazysync sees it. lazysync
quits on `q` or `ZZ`, so nothing treats `ctrl+c` as "exit". Whatever you leave
bound to `Cancel` is also what backs out of a half-typed chord.

**Reach for `base` only if you mean "start from nothing".** It replaces the
mode's defaults *wholesale*, so any action you leave out ends up with no key —
and the symptom is a key that silently does nothing, which reads like a bug
rather than a gap in your config. For "my own keys for a handful of actions",
use `set`.

Whichever you use, check it. `lazysync keys` prints what your config resolves
to and then names any action left with no key:

```console
$ lazysync keys --mode browser
[keys.browser]
  MoveDown             e
  ...
  # unbound in this mode, but bound by default:
  # CycleSort          Next sort key
```

Actions go missing from more than `base`: a `set` or `extra` that takes a key
another action was using strands it, and so does an `unbind` aimed at a chord
prefix. The report catches all of them.

The help overlay (`?`) and every on-screen hint are generated from the same
resolved keymap, so nothing in the UI can claim a binding you do not have. `?`
has three columns — keys, action name, description — and the middle one is the
exact spelling `[keys.*]` accepts, so `SyncMirror` pastes straight into
`set = [["SyncMirror", "sm"]]`.

```
    sm      SyncMirror     One-way local to remote; DELETES what is not local
```

**The yes/no dialog is its own mode.** `[keys.question]` is separate from
`[keys.confirm]` because the two disagree about `n`: a motion in a remapped
browser-style keymap, and the answer "no" in a dialog. It is two buttons —
`←`/`→`, `h`/`l` or Tab move between them, Enter takes the selected one, `y`
and `n` answer directly. **It opens on "no"**, so the keystroke you press
without reading declines.

### Chords

Press `s` and the key bar becomes the list of what it can still become, with
the keys so far echoed bottom-right, the way vim shows a half-typed command.

A chord **waits as long as you do**. `chord_timeout_ms` is not a clock on
typing one — it only applies where a chord has a *shorter* binding to fall
back on, like `d` alongside `dd`, which none of the defaults has. To back out,
press whatever your keymap binds to `Cancel`; it is spent on the chord, so
backing out of `sp` does not also close the screen you are on.

## zide integration

lazysync is built to be opened as a [zide][zide] floating pane the way
`lazygit` is. Starting in a directory matching a bookmark's `local_path` opens
that bookmark directly — exact match first, then the deepest `local_path` that
is a prefix of the working directory, pre-positioning the remote pane at the
corresponding subpath. So popping the popup in `~/proj/src/api` lands both
panes in `src/api`.

```toml
[zide]
auto_open_bookmark = true
match = "ancestor"   # "exact" | "ancestor" | "off"
```

### Hiding the popup without dropping the connection

Quitting closes the connection, which makes "I want my terminal back for a
minute" cost a reconnect. `Hide` asks the host to stop showing the pane and
keeps running behind it, so the connection, the marks, the cursor and a
transfer in flight are all still there when it comes back.

```toml
[zide]
hide_command = ["zellij", "action", "hide-floating-panes"]

[keys.browser]
set = [["Hide", "esc"]]
```

Both halves are needed and neither has a default: lazysync cannot know what is
hosting it, so nothing is guessed — and because the command is empty out of
the box, `Hide` starts with no key rather than a key that does nothing. The
command is a list because splitting a string takes a shell, and it is waited
for, so it has to return promptly as `zellij action` does.

**Bringing the pane back is the host's job** — `ToggleFloatingPanes`, `Alt+f`
by default in zellij. A keybind that *runs* lazysync starts a second one
beside the hidden pane rather than revealing it.

## Development

```sh
nix develop          # or direnv allow
cargo test
cargo clippy --all-targets -- --deny warnings
cargo fmt --check
```

The dev shell carries `rsync`, `rclone`, and an `sshd`/`minio` pair for the
integration fixtures — a sync planner tested only against a mock agrees with
the mock and nothing else.

`.envrc` points `cargo run` at a scratch config tree under `.dev/`, so hacking
on the bookmark store doesn't edit the bookmarks you actually use.

## Prior art

- [termscp][termscp] — the feature set this starts from, and the source of the
  `remotefs-*` backend crates
- [inlyne][inlyne] — the keybinding config model
- [rclone][rclone] / rsync — the sync semantics worth copying
- [lazygit][lazygit] — the popup-in-a-pane workflow, and the password prompt

## License

MIT OR Apache-2.0, at your option.

[termscp]: https://github.com/veeso/termscp
[inlyne]: https://github.com/Inlyne-Project/inlyne
[zide]: https://github.com/guttermonk/zide
[rclone]: https://rclone.org
[lazygit]: https://github.com/jesseduffield/lazygit
