//! FTP against a real server.
//!
//! A protocol backend tested only against a mock agrees with the mock and
//! nothing else, so these run against an actual FTP server started by
//! `tests/fixtures/ftpd.sh` -- loopback only, on a high port, serving a
//! throwaway directory.
//!
//! FTP earns this more than most protocols. Its directory listing format is
//! not standardised, so parsing one is guesswork until a server has produced
//! it. Its working directory is stateful, so every path we send depends on
//! where the session happens to be. Data moves over a *second* connection
//! negotiated by `PASV`, which a mock does not model at all. And `MFMT` --
//! setting a modification time -- is an extension many servers lack, which
//! turns out to decide whether a sync re-copies its whole tree on every run.
//! See [`a_second_push_over_ftp_finds_nothing_to_do`], which is the test that
//! caught it.
//!
//! They skip when the fixture cannot run, rather than failing: a contributor
//! without `pyftpdlib` should still get a green `cargo test`. The Nix dev
//! shell provides it, so the skip does not quietly hide a regression for
//! anyone following CONTRIBUTING.md.

use std::{
    collections::HashMap,
    path::{Path, PathBuf},
    process::Command,
    sync::atomic::{AtomicUsize, Ordering},
    time::Duration,
};

use lazysync::{
    config::Connection,
    connection::{Protocol, Secret, Target},
    vfs::{ftp, EntryKind, Vfs, VfsError},
};

/// The stall timeout a real session runs with.
///
/// Taken from the default config rather than written out here, so these tests
/// exercise the sockets as the application actually configures them -- a
/// timeout that stopped being applied would otherwise go unnoticed, since
/// every one of these servers answers immediately.
fn timeout() -> Option<Duration> {
    Connection::default().timeout()
}

/// A running fixture, torn down on drop.
struct Server {
    work: PathBuf,
    port: u16,
    /// A second server on which TLS is required, with a self-signed
    /// certificate. `None` when the fixture could not produce one.
    tls_port: Option<u16>,
    /// A third server with no MLSD, whose LIST hides dotfiles unless asked
    /// with `-a` -- the shape of server the fallback exists for.
    legacy_port: Option<u16>,
    /// A fourth with MLSD *and* an `ls`-style LIST, which is what ProFTPD,
    /// vsftpd and Pure-FTPd all do -- and the only one here that can fail
    /// the dotfile stat tests.
    ls_port: Option<u16>,
    user: String,
    pass: String,
    /// The directory the server exposes, on this machine's disk.
    ///
    /// Results are checked here rather than through the client that wrote
    /// them: a backend that misreports what it did would otherwise agree with
    /// itself.
    root: PathBuf,
}

impl Server {
    /// Start one, or `None` if the fixture cannot run here.
    fn start() -> Option<Self> {
        if which("python3").is_none() {
            eprintln!("skipping: no python3");
            return None;
        }

        let script = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/ftpd.sh");

        // A directory per *server*, not per process: cargo runs these in
        // parallel within one binary and the fixture script starts by
        // `rm -rf`ing its work directory, so a shared path means one test
        // deletes another's served tree out from under it.
        static NEXT: AtomicUsize = AtomicUsize::new(0);
        let work = std::env::temp_dir().join(format!(
            "lazysync-ftpd-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));

        let output = Command::new("bash")
            .arg(&script)
            .arg("start")
            .arg(&work)
            .output()
            .ok()?;

        if !output.status.success() {
            eprintln!(
                "skipping: the ftpd fixture failed: {}",
                String::from_utf8_lossy(&output.stderr)
            );
            return None;
        }

        // The script emits `export NAME=value` lines.
        let exports: HashMap<String, String> = String::from_utf8_lossy(&output.stdout)
            .lines()
            .filter_map(|line| line.strip_prefix("export "))
            .filter_map(|line| line.split_once('='))
            .map(|(k, v)| (k.to_owned(), v.to_owned()))
            .collect();

        Some(Self {
            port: exports.get("LAZYSYNC_TEST_FTP_PORT")?.parse().ok()?,
            // Absent when openssl could not make a certificate, which is a
            // skip rather than a failure.
            tls_port: exports
                .get("LAZYSYNC_TEST_FTPS_PORT")
                .and_then(|value| value.parse().ok()),
            // Likewise absent if the pre-RFC-3659 server could not start.
            legacy_port: exports
                .get("LAZYSYNC_TEST_FTP_LEGACY_PORT")
                .and_then(|value| value.parse().ok()),
            ls_port: exports
                .get("LAZYSYNC_TEST_FTP_LS_PORT")
                .and_then(|value| value.parse().ok()),
            user: exports.get("LAZYSYNC_TEST_FTP_USER")?.clone(),
            pass: exports.get("LAZYSYNC_TEST_FTP_PASS")?.clone(),
            root: PathBuf::from(exports.get("LAZYSYNC_TEST_FTP_ROOT")?),
            work,
        })
    }

    fn target(&self) -> Target {
        let mut target = Target::new(Protocol::Ftp, "127.0.0.1");
        target.port = Some(self.port);
        target.username = Some(self.user.clone());
        target
    }

    fn secret(&self) -> Secret {
        Secret::new(self.pass.clone())
    }

    fn open(&self) -> lazysync::vfs::RemoteAdapter {
        ftp::open(&self.target(), Some(&self.secret()), timeout()).expect("open an FTP session")
    }

    /// Take the server away, leaving any open session dead.
    ///
    /// The same teardown `Drop` runs, early and on purpose: a client holding
    /// a session that has stopped answering is a state worth testing against
    /// rather than only meeting in a bug report. Dropping twice is harmless
    /// -- the script is idempotent and the directory removal is best effort.
    fn stop(&self) {
        let script = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/ftpd.sh");
        let _ = Command::new("bash")
            .arg(script)
            .arg("stop")
            .arg(&self.work)
            .status();
    }

    /// A session against the pre-RFC-3659 server, or `None` to skip.
    fn open_legacy(&self) -> Option<lazysync::vfs::RemoteAdapter> {
        let Some(port) = self.legacy_port else {
            eprintln!("skipping: the legacy FTP server is not running");
            return None;
        };

        let mut target = self.target();
        target.port = Some(port);
        Some(
            ftp::open(&target, Some(&self.secret()), timeout()).expect("open a legacy FTP session"),
        )
    }

    /// A session against the server that behaves like the ones in the wild:
    /// `MLSD` for listings, `ls` for `LIST`. `None` to skip.
    ///
    /// Worth the extra server, because it is the only one here that can fail
    /// the dotfile tests. The stock pyftpdlib builds its own `LIST` and puts
    /// dotfiles in it, so against that one a client asking the wrong question
    /// gets the right answer anyway -- which is precisely how the reported
    /// bug survived a suite that already had dotfile coverage.
    fn open_ls_listing(&self) -> Option<lazysync::vfs::RemoteAdapter> {
        let Some(port) = self.ls_port else {
            eprintln!("skipping: the ls-listing FTP server is not running");
            return None;
        };

        let mut target = self.target();
        target.port = Some(port);
        Some(
            ftp::open(&target, Some(&self.secret()), timeout())
                .expect("open an ls-listing FTP session"),
        )
    }

    /// The server confines the login to its served directory, so every path
    /// the client sends is relative to that -- `/` *is* `self.root`.
    fn remote(&self, relative: &str) -> PathBuf {
        if relative.is_empty() {
            PathBuf::from("/")
        } else {
            Path::new("/").join(relative)
        }
    }
}

impl Drop for Server {
    fn drop(&mut self) {
        let script = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/ftpd.sh");
        let _ = Command::new("bash")
            .arg(script)
            .arg("stop")
            .arg(&self.work)
            .status();
        let _ = std::fs::remove_dir_all(&self.work);
    }
}

fn which(program: &str) -> Option<PathBuf> {
    std::env::var_os("PATH").and_then(|paths| {
        std::env::split_paths(&paths)
            .map(|dir| dir.join(program))
            .find(|candidate| candidate.is_file())
    })
}

macro_rules! server {
    () => {
        match Server::start() {
            Some(server) => server,
            None => return,
        }
    };
}

/// The end-to-end case: connect and list a real remote directory.
///
/// The sizes are asserted exactly, because the point of running a real server
/// is that its LIST output is parsed rather than imagined -- a parser that
/// grabbed the wrong column would still produce plausible-looking entries.
#[test]
fn an_ftp_session_lists_a_remote_directory() {
    let server = server!();
    let mut fs = server.open();

    assert_eq!(fs.scheme(), "ftp");
    assert!(fs.is_connected());

    let mut entries = fs
        .list(&server.remote(""))
        .expect("list the served directory");
    entries.sort_by(|a, b| a.name.cmp(&b.name));

    let names: Vec<&str> = entries.iter().map(|e| e.name.as_str()).collect();
    assert_eq!(names, [".hidden", "README.md", "docs", "src"]);

    let readme = entries.iter().find(|e| e.name == "README.md").unwrap();
    assert_eq!(readme.kind, EntryKind::File);
    assert_eq!(
        readme.size, 9,
        "the fixture writes exactly 'hello ftp'; a misread LIST column would still look \
         like a number"
    );
    assert!(
        readme.mtime.is_some(),
        "FTP does report a modification time -- it is setting one it cannot do"
    );

    let hidden = entries.iter().find(|e| e.name == ".hidden").unwrap();
    assert_eq!(hidden.size, 1);
    assert!(hidden.is_hidden());

    let src = entries.iter().find(|e| e.name == "src").unwrap();
    assert_eq!(
        src.kind,
        EntryKind::Dir,
        "a LIST line's leading `d` is the only thing distinguishing a directory here"
    );
    assert!(src.is_dir_like());
}

/// Capabilities have to describe the protocol honestly, because the planner's
/// comparison rules key off them.
#[test]
fn an_ftp_session_reports_honest_capabilities() {
    let server = server!();
    let fs = server.open();
    let capabilities = fs.capabilities();

    assert!(capabilities.mtime, "MDTM and LIST both carry one");
    assert!(
        !capabilities.set_mtime,
        "MFMT is not in the base protocol; claiming it would make the planner compare \
         timestamps that can never agree"
    );
    assert!(!capabilities.mode, "FTP has no Unix mode bits of its own");
    assert!(
        capabilities.mtime_granularity_secs >= 1,
        "LIST reports minutes and MDTM seconds; sub-second precision is not on offer"
    );
}

#[test]
fn navigating_into_a_subdirectory_works() {
    let server = server!();
    let mut fs = server.open();

    let nested = server.remote("src/api");
    assert!(fs.is_dir(&nested));

    let entries = fs.list(&nested).expect("list src/api");
    assert_eq!(entries.len(), 1);
    assert_eq!(entries[0].name, "handler.rs");
    assert_eq!(entries[0].size, 6);

    // And a path that is not there must read as absent rather than as an
    // error, which is what lets synchronized browsing ghost a position
    // instead of showing a failure.
    assert!(!fs.is_dir(&server.remote("nope")));
    let err = fs.list(&server.remote("nope")).unwrap_err();
    assert!(
        err.is_not_found(),
        "synchronized browsing depends on this being not-found: {err}"
    );
}

#[test]
fn creating_a_remote_directory_works() {
    let server = server!();
    let mut fs = server.open();

    // Nested, to exercise the create-missing-parents walk that
    // `sync_browse.on_missing = "create"` relies on. FTP has no mkdir -p:
    // `MKD` makes exactly one level, so the walk is ours.
    fs.create_dir(&server.remote("made/by/lazysync"))
        .expect("create nested directories");
    assert!(
        server.root.join("made/by/lazysync").is_dir(),
        "the directories should exist on the server's disk"
    );

    // Doing it again is not an error: two panes following each other can both
    // ask for the same path.
    fs.create_dir(&server.remote("made/by/lazysync"))
        .expect("creating twice should succeed");
}

/// **Creating a directory asks downwards, so no stat ever has a missing
/// parent.**
///
/// The order is the fix, not an implementation detail. Asking from the
/// deepest path up means the first question is about a path whose parent may
/// not exist -- and `remotefs-ftp` answers a stat by listing the parent, so
/// that question is a `LIST` of a directory that is not there. The server
/// accepts it and refuses at completion; the library reads that as a control
/// channel out of sync and marks the session unusable for good.
///
/// Three missing levels at once, which is what a mirror's backup directory
/// needs on its first run. The session still being usable afterwards is the
/// assertion that matters.
#[test]
fn creating_several_missing_levels_leaves_the_session_alive() {
    let server = server!();
    let mut fs = server.open();

    fs.create_dir(&server.remote(".lazysync-backup/activists/challenges"))
        .expect("create three levels that do not exist");

    assert!(
        server
            .root
            .join(".lazysync-backup/activists/challenges")
            .is_dir(),
        "every level has to exist on the server's disk"
    );

    // The part the mirror needed: more work afterwards, on the same session.
    fs.list(&server.remote(".lazysync-backup"))
        .expect("the session must still be usable");
    fs.create_dir(&server.remote(".lazysync-backup/activists/other"))
        .expect("and still able to create more");
}

/// **Asking about a path under a directory that does not exist must not kill
/// the session.**
///
/// This is the whole of a mirror that could not run. Its first act is to
/// check for its backup directory, which on the first mirror has never
/// existed -- and `remotefs-ftp` stats by listing the *parent*, so the check
/// became `LIST` of a directory that is not there. The server accepts that
/// and refuses at completion; `remotefs-ftp` reads the refusal as a control
/// channel out of sync and marks the connection unusable; every call after it
/// fails, whatever it is about. One missing directory, a hundred and fifty
/// rows that never ran, and three reports of a connection that kept dropping.
///
/// The answer is to believe the first reply: `MLST` already said the path is
/// not there, so nothing asks a second time.
#[test]
fn a_missing_path_under_a_missing_parent_leaves_the_session_alive() {
    let server = server!();
    let mut fs = server.open();

    let absent = server.remote("not-there/either");
    let error = fs
        .stat(&absent)
        .expect_err("the path does not exist, so the stat must fail");
    assert!(
        error.is_not_found(),
        "and it has to fail as missing rather than as a protocol error: {error}"
    );

    // The part that matters: the session is still usable afterwards.
    fs.list(&server.remote(""))
        .expect("the session must survive a question about a path that is not there");

    // And the directory can then be created, which is what the caller wanted
    // all along.
    fs.create_dir(&absent).expect("create it");
    assert!(server.root.join("not-there/either").is_dir());
}

/// **A session that has died must not turn into a request to create `/`.**
///
/// The walk that finds the missing parents used to ask `is_dir`, which
/// answers a `bool` -- so a connection error and "there is nothing there"
/// arrived as the same `false`. On a dead session every ancestor then looked
/// missing, the walk ran to the top, and the first thing lazysync tried to
/// create was the filesystem root. What the user saw, applying a mirror whose
/// FTPS session had gone while the plan was on screen, was
/// `creating /: connection error`: a message naming neither the directory it
/// wanted nor the thing that was wrong.
#[test]
fn creating_a_directory_on_a_dead_session_names_the_directory_not_the_root() {
    let server = server!();
    let mut fs = server.open();

    // Prove the session worked before it is taken away, so a failure here
    // cannot be mistaken for the fixture never having connected.
    fs.list(&server.remote("")).expect("the session works");

    server.stop();

    let wanted = server.remote("made/by/lazysync");
    let error = fs
        .create_dir(&wanted)
        .expect_err("a dead session cannot create anything");

    let message = error.to_string();
    assert!(
        !message.contains("creating /:"),
        "it must not have walked up to the root: {message}"
    );
    assert!(
        error.is_connection_lost(),
        "and it has to be reported as the connection going, not as a missing path: {message}"
    );
}

/// Wrong credentials have to surface as an authentication failure, because
/// that is the one error the user can act on by retyping something -- and a
/// bookmark prompts for exactly that.
#[test]
fn a_bad_password_reports_an_authentication_failure() {
    let server = server!();

    match ftp::open(
        &server.target(),
        Some(&Secret::new("not-the-password")),
        timeout(),
    ) {
        Err(VfsError::AuthFailed(_)) => {}
        Err(other) => panic!("expected AuthFailed, got {other}"),
        Ok(_) => panic!("a password the server does not accept must not authenticate"),
    }
}

/// Logging in lands in the account's own directory, which is what makes
/// `ftp://host` with no path open somewhere useful.
#[test]
fn the_session_reports_a_home_directory() {
    let server = server!();
    let mut fs = server.open();

    let home = fs.home().expect("PWD after login should give a home");
    assert!(
        home.is_absolute(),
        "a relative home would be interpreted against whatever the session's cwd later \
         became: {home:?}"
    );
    assert!(fs.is_dir(&home), "the home it reports has to be listable");
}

/// Planning and applying a sync over a real FTP connection.
///
/// The local-to-local tests cover the planner's logic; this covers what only a
/// network backend exercises -- writing over a `PASV` data connection, the
/// partial-file rename on the remote side, and the directory walk.
#[test]
fn a_push_over_ftp_transfers_files() {
    use lazysync::{
        config::Config,
        sync::{
            diff::{self, Direction},
            executor,
            safety::DeletePolicy,
            transfer::Settings,
        },
        vfs::LocalFs,
    };

    let server = server!();
    let mut remote = server.open();

    // A local tree to push: two new files and one that differs.
    let local_dir = server.work.join("local");
    std::fs::create_dir_all(local_dir.join("nested")).unwrap();
    std::fs::write(local_dir.join("fresh.txt"), b"brand new").unwrap();
    std::fs::write(local_dir.join("nested/deep.txt"), b"deeper").unwrap();
    // Same name as a file the server already has, different content.
    std::fs::write(local_dir.join("README.md"), b"replaced from local").unwrap();

    let mut local = LocalFs::new();
    let config = Config::default();
    let remote_root = server.remote("");

    let plan = diff::plan(
        diff::Endpoint {
            fs: &mut local,
            root: &local_dir,
            label: "local".into(),
        },
        diff::Endpoint {
            fs: &mut remote,
            root: &remote_root,
            label: "remote".into(),
        },
        Direction {
            source: 0,
            delete_extraneous: false,
        },
        &config,
    );

    // The confirmation window's whole purpose: both sides of an overwrite.
    let readme = plan
        .rows
        .iter()
        .find(|r| r.path == Path::new("README.md"))
        .expect("README.md should be in the plan");
    assert!(
        readme.source.is_some() && readme.dest.is_some(),
        "the window needs both sides of a remote overwrite"
    );
    assert_eq!(
        readme.dest.unwrap().size,
        9,
        "the size being overwritten is read off the server, not guessed"
    );

    let report = executor::apply(
        &mut local,
        &local_dir,
        &mut remote,
        &remote_root,
        &plan,
        &Settings::transient(DeletePolicy::Remove),
    );

    assert_eq!(report.failures().count(), 0, "{:?}", report.applied);

    assert_eq!(
        std::fs::read_to_string(server.root.join("fresh.txt")).unwrap(),
        "brand new"
    );
    assert_eq!(
        std::fs::read_to_string(server.root.join("nested/deep.txt")).unwrap(),
        "deeper",
        "a nested create has to bring its directory with it, over FTP too"
    );
    assert_eq!(
        std::fs::read_to_string(server.root.join("README.md")).unwrap(),
        "replaced from local",
        "the overwrite path is the one FTP makes awkward: no atomic replacing rename"
    );

    // No partial files left in the remote tree: one would show up in the next
    // plan as a file to sync back.
    let leftovers: Vec<_> = std::fs::read_dir(&server.root)
        .unwrap()
        .filter_map(Result::ok)
        .map(|e| e.file_name().to_string_lossy().into_owned())
        .filter(|n| n.contains("lazysync-part"))
        .collect();
    assert!(leftovers.is_empty(), "{leftovers:?}");
}

/// The test that mattered: a second sync of an unchanged tree must find
/// nothing to do.
///
/// FTP cannot set a modification time, so every file it receives carries the
/// time it was *uploaded*. Comparing that against the source's timestamp can
/// never agree, which meant the second run re-copied the entire tree -- for
/// ever, on every run. No mock would have shown this: a mock that stores
/// whatever mtime it is handed makes the comparison pass.
///
/// The fix is in `compare`: a timestamp comparison needs the destination to be
/// able to *preserve* the source's time, not merely to report one, so FTP
/// degrades to a size comparison and the window says `size` as the method it
/// used.
#[test]
fn a_second_push_over_ftp_finds_nothing_to_do() {
    use lazysync::{
        config::Config,
        sync::{
            compare::{Method, Reason},
            diff::{self, Direction},
            executor,
            safety::DeletePolicy,
            transfer::Settings,
        },
        vfs::LocalFs,
    };

    let server = server!();
    let mut remote = server.open();

    let local_dir = server.work.join("local2");
    std::fs::create_dir_all(&local_dir).unwrap();
    std::fs::write(local_dir.join("a.txt"), b"content").unwrap();
    // Deliberately old, so an mtime comparison against the upload time cannot
    // accidentally fall inside the tolerance window.
    filetime::set_file_mtime(
        local_dir.join("a.txt"),
        filetime::FileTime::from_unix_time(1_700_000_000, 0),
    )
    .unwrap();

    let mut local = LocalFs::new();
    let config = Config::default();
    let remote_root = server.remote("");

    let build = |local: &mut LocalFs, remote: &mut lazysync::vfs::RemoteAdapter| {
        diff::plan(
            diff::Endpoint {
                fs: local,
                root: &local_dir,
                label: "local".into(),
            },
            diff::Endpoint {
                fs: remote,
                root: &remote_root,
                label: "remote".into(),
            },
            Direction {
                source: 0,
                delete_extraneous: false,
            },
            &config,
        )
    };

    let first = build(&mut local, &mut remote);
    assert_eq!(first.totals().operations(), 1);

    let report = executor::apply(
        &mut local,
        &local_dir,
        &mut remote,
        &remote_root,
        &first,
        &Settings::transient(DeletePolicy::Remove),
    );
    assert_eq!(report.failures().count(), 0, "{:?}", report.applied);

    let second = build(&mut local, &mut remote);
    assert_eq!(
        second.totals().operations(),
        0,
        "a sync that re-copies an unchanged tree is the failure the whole comparison design \
         exists to avoid: {:?}",
        second
            .rows
            .iter()
            .filter(|r| r.needs_review())
            .map(|r| (&r.path, r.reason))
            .collect::<Vec<_>>()
    );

    // And it has to say *why* it considered them equal. "same size and time"
    // would be a lie here -- the times differ by years and were not consulted.
    let row = second
        .rows
        .iter()
        .find(|r| r.path == Path::new("a.txt"))
        .expect("a.txt should still be in the plan as a skip");
    assert_eq!(row.method, Method::SizeOnly);
    assert_eq!(
        row.reason,
        Reason::SameSizeTimesNotPreserved,
        "the window must not claim a timestamp check it could not make"
    );
}

/// Reading back over FTP, which is the pull direction and a separate code path
/// from the write.
#[test]
fn a_remote_file_can_be_read_back() {
    let server = server!();
    let mut fs = server.open();

    let mut buffer = Vec::new();
    let bytes = fs
        .read_into(&server.remote("README.md"), &mut buffer)
        .expect("read a remote file");

    assert_eq!(bytes, 9);
    assert_eq!(String::from_utf8_lossy(&buffer), "hello ftp");
}

/// The declared mtime granularity has to cover what `LIST` actually loses.
///
/// `remotefs-ftp` lists with `LIST`, whose format is `ls -l` output: a recent
/// file shows `Oct 24 22:52` and loses the seconds, while one older than about
/// six months shows `Nov 14  2023` and loses the time entirely. So the error
/// is not a second or a minute -- it is up to a full day.
///
/// Why it matters: on a *pull* the FTP side is the source and the local side
/// the destination, so timestamps are compared for real. Declaring 1 second
/// would put every remote timestamp outside tolerance and make an identical
/// tree read as completely changed.
#[test]
fn the_declared_mtime_granularity_covers_what_list_loses() {
    let server = server!();

    // Two files: one from today, one from 2023, both with non-zero seconds so
    // the rounding is visible.
    let today = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_secs() as i64;
    let cases = [
        ("recent.txt", today / 60 * 60 + 17),
        ("old.txt", 1_700_000_017),
    ];

    for (name, epoch) in cases {
        std::fs::write(server.root.join(name), b"xxxxx").unwrap();
        filetime::set_file_mtime(
            server.root.join(name),
            filetime::FileTime::from_unix_time(epoch, 0),
        )
        .unwrap();
    }

    let mut fs = server.open();
    let entries = fs.list(&server.remote("")).expect("list");
    let granularity = Protocol::Ftp.capabilities().mtime_granularity_secs as i64;

    let mut worst = 0;
    for (name, epoch) in cases {
        let entry = entries
            .iter()
            .find(|e| e.name == name)
            .unwrap_or_else(|| panic!("{name} should be listed"));
        let reported = entry.mtime.expect("FTP reports a time").timestamp();
        let error = (reported - epoch).abs();
        worst = worst.max(error);

        assert!(
            error <= granularity,
            "{name}: the server reported a time {error}s from the real one, outside the \
             {granularity}s granularity lazysync claims. A claim narrower than the protocol's \
             real precision makes an unchanged tree look entirely changed."
        );
    }

    // And the claim must not be wildly loose either -- that costs real
    // detection. One day is the honest figure; a week would not be.
    assert!(
        granularity <= 86_400,
        "granularity of {granularity}s is looser than LIST's actual worst case"
    );

    // Against this server the error is nothing at all, because the listing
    // goes out as `MLSD` -- see `mlsd_reports_the_exact_second`. The claim
    // stays at a day regardless: it is declared per protocol, and a server
    // with no `MLST` in its `FEAT` still answers with `ls`.
    assert!(
        worst <= granularity,
        "worst error {worst}s is outside the claim of {granularity}s"
    );
}

/// `MLSD` is what makes dotfiles appear, and the timestamp is how to prove
/// it is the command being sent.
///
/// `.htaccess` is the file this was reported over: FileZilla showed it,
/// lazysync did not, because `LIST` is answered with `ls` and `ls` hides
/// dotfiles. This fixture's `LIST` happens to show them -- pyftpdlib does
/// its own listing rather than shelling out -- so a test that only checked
/// for the name would have passed throughout the bug.
///
/// The timestamp cannot be faked by the wrong command. `LIST` renders a date
/// older than six months as `Nov 14  2023`, losing the clock entirely, so an
/// mtime that comes back exact to the second can only have come from
/// `modify=20231114221337`.
#[test]
fn mlsd_reports_the_exact_second() {
    let server = server!();

    // Deliberately old, which is where LIST's format loses the most.
    let epoch = 1_700_000_017;
    std::fs::write(server.root.join(".htaccess"), b"deny from all").unwrap();
    filetime::set_file_mtime(
        server.root.join(".htaccess"),
        filetime::FileTime::from_unix_time(epoch, 0),
    )
    .unwrap();

    let mut fs = server.open();
    let entries = fs.list(&server.remote("")).expect("list");

    let htaccess = entries
        .iter()
        .find(|e| e.name == ".htaccess")
        .expect("a dotfile has to be listed at all");
    assert!(htaccess.is_hidden());
    assert_eq!(
        htaccess.mtime.expect("a time").timestamp(),
        epoch,
        "an exact second means MLSD; LIST would have rounded this to midnight"
    );

    // And the stat the executor takes before an overwrite has to agree with
    // the listing the plan was built from. When they disagreed, every
    // overwrite was skipped as "the destination changed after the plan was
    // built" -- a sync that reported success and did nothing.
    let stat = fs.stat(&server.remote(".htaccess")).expect("stat");
    assert_eq!(
        stat.mtime, htaccess.mtime,
        "stat and list must answer with the same command"
    );
}

/// A server with no `MLSD` still has to produce its dotfiles.
///
/// The fixture for this one hides them the way `ls` does -- which is the
/// whole reason `LIST -a` is worth sending, and something the stock
/// pyftpdlib cannot demonstrate, since its own `LIST` shows dotfiles
/// regardless. Without the fallback, `.hidden` is simply absent here.
///
/// It also exercises the second of the two forms: this server reads `-a` on
/// its own but takes `-a /path` for a filename, so the listing only arrives
/// if the client changes directory and asks again.
#[test]
fn a_server_without_mlsd_is_asked_for_dotfiles_with_dash_a() {
    let server = server!();
    let Some(mut fs) = server.open_legacy() else {
        return;
    };

    let entries = fs.list(&server.remote("")).expect("list");
    let names: Vec<&str> = entries.iter().map(|e| e.name.as_str()).collect();

    assert!(
        names.contains(&".hidden"),
        "a dotfile on a server that hides them needs asking for: {names:?}"
    );
    assert!(
        names.contains(&"README.md") && names.contains(&"src"),
        "and everything else still arrives: {names:?}"
    );
    assert!(
        !names.iter().any(|name| matches!(*name, "." | "..")),
        "`.` and `..` are not entries: {names:?}"
    );

    // The sizes come from the same `ls -l` columns the ordinary path parses,
    // so a fallback that misread one would still look plausible.
    let readme = entries.iter().find(|e| e.name == "README.md").unwrap();
    assert_eq!(readme.size, 9);
    let hidden = entries.iter().find(|e| e.name == ".hidden").unwrap();
    assert_eq!(hidden.size, 1);
    assert_eq!(hidden.kind, EntryKind::File);

    // And the working directory is where it started, since the second form
    // has to `CWD` to ask: a session left somewhere else would make every
    // relative path after it land in the wrong place.
    let nested = fs.list(&server.remote("src")).expect("list a subdirectory");
    assert_eq!(
        nested.iter().map(|e| e.name.as_str()).collect::<Vec<_>>(),
        ["api"],
        "a second listing has to start from where the first one left the session"
    );
}

/// A setgid directory must not take the listing down with it.
///
/// suppaftp refuses a five-digit `UNIX.mode` -- the whole line, not the fact
/// -- and `MLSD` falling back on one bad line means falling back to `LIST`,
/// which hides dotfiles. So on the server this was reported from, where `..`
/// is sticky and group-writable directories are setgid, the dotfiles stayed
/// invisible even with `MLSD` being sent. One row's permission bits are worth
/// losing; a directory's dotfiles are not.
#[test]
fn a_setgid_directory_does_not_hide_the_dotfiles_beside_it() {
    use std::os::unix::fs::PermissionsExt as _;

    let server = server!();

    std::fs::write(server.root.join(".htaccess"), b"deny from all").unwrap();
    let uploads = server.root.join("uploads");
    std::fs::create_dir_all(&uploads).unwrap();
    // 02775: setgid, which is what a shared host sets on anything a group
    // writes to. Skipped rather than failed where the filesystem will not
    // keep the bit, which some will not.
    std::fs::set_permissions(&uploads, std::fs::Permissions::from_mode(0o2775)).unwrap();
    if std::fs::metadata(&uploads).unwrap().permissions().mode() & 0o2000 == 0 {
        eprintln!("skipping: the filesystem dropped the setgid bit");
        return;
    }

    let mut fs = server.open();
    let entries = fs.list(&server.remote("")).expect("list");
    let names: Vec<&str> = entries.iter().map(|e| e.name.as_str()).collect();

    assert!(
        names.contains(&".htaccess"),
        "a setgid directory beside it must not cost the dotfile its place: {names:?}"
    );
    assert!(
        names.contains(&"uploads"),
        "and the directory itself is still listed, minus only its mode bits: {names:?}"
    );
}

/// An FTPS server whose certificate is signed by nobody must be **refused**.
///
/// There is deliberately no accept-invalid-certs option, so this is the whole
/// of what `ftps://` promises: a session that silently trusted any certificate
/// would be worse than a plaintext one, because the scheme in the status bar
/// would say it was safe.
///
/// A self-signed certificate is the only kind a test can mint, so this fixture
/// can only prove the refusal, never a successful handshake. The refusal is
/// the half worth pinning.
#[test]
fn an_untrusted_ftps_certificate_is_refused() {
    let server = server!();
    let Some(tls_port) = server.tls_port else {
        eprintln!("skipping: no openssl, so no certificate to be untrusted");
        return;
    };

    let mut target = server.target();
    target.protocol = Protocol::Ftps;
    target.port = Some(tls_port);

    match ftp::open(&target, Some(&server.secret()), timeout()) {
        Ok(_) => panic!(
            "a certificate signed by nobody was accepted -- `ftps://` would then be a claim \
             lazysync cannot back"
        ),
        Err(VfsError::AuthFailed(message)) => panic!(
            "refused, but reported as an authentication failure: {message}. That invites \
             retyping the password at a server whose certificate did not verify"
        ),
        Err(other) => {
            // The *reason* has to survive into the message, not just the
            // failure. "could not connect" would send someone to check their
            // firewall over what is actually an untrusted certificate -- and
            // it would let this test keep passing if the TLS layer were
            // removed entirely, which is how it passed once already.
            let message = other.to_string().to_lowercase();
            assert!(
                [
                    "certificate",
                    "tls",
                    "ssl",
                    "secure",
                    "verif",
                    "unknown issuer"
                ]
                .iter()
                .any(|needle| message.contains(needle)),
                "the error has to say it was a certificate problem, or the user goes looking \
                 at the wrong thing: {other}"
            );
        }
    }
}

/// And the plaintext port must stay plaintext. `ftps://` against a server that
/// does not offer `AUTH TLS` has to fail rather than quietly continuing in the
/// clear.
#[test]
fn ftps_against_a_plaintext_server_does_not_fall_back() {
    let server = server!();

    let mut target = server.target();
    target.protocol = Protocol::Ftps;
    // The plaintext server, which has no certificate at all.
    target.port = Some(server.port);

    assert!(
        ftp::open(&target, Some(&server.secret()), timeout()).is_err(),
        "an `ftps://` connection that completes without TLS is the one outcome that must \
         never happen quietly"
    );
}

/// Connecting to a port nothing is listening on must fail promptly rather than
/// hanging, because the blocking `Vfs` means a hang blocks the draw loop.
#[test]
fn an_unreachable_host_fails_rather_than_hanging() {
    let mut target = Target::new(Protocol::Ftp, "127.0.0.1");
    // Port 1 on loopback: refused immediately rather than timing out.
    target.port = Some(1);

    let started = std::time::Instant::now();
    let result = ftp::open(&target, None, timeout());

    assert!(result.is_err(), "nothing is listening on port 1");
    assert!(
        started.elapsed() < std::time::Duration::from_secs(16),
        "a refused connection took {:?}; the UI thread is blocked for that whole time",
        started.elapsed()
    );
}

/// Leaving the browser with a live connection must ask first.
///
/// `c` goes back to the connection list, and the list cannot navigate back
/// to a live browser -- so the only route back is to open a bookmark again,
/// which reconnects. That makes `c` a session-ending key sitting next to
/// nothing destructive, which is exactly the shape of a keystroke worth
/// confirming.
///
/// Driven against a real server rather than a stub, because the branch turns
/// on a pane holding something that is genuinely not the local filesystem.
#[test]
fn closing_a_live_connection_asks_first() {
    use lazysync::{
        app::{App, Overlay, Pending, Screen},
        browser::Pane,
        config::Config,
        keys::Action,
    };

    let server = server!();
    let config = Config::default();

    let here = server.work.clone();
    let mut app = App::new(config.clone(), here.clone(), here).expect("build an app");
    app.panes[1] = Pane::new(Box::new(server.open()), server.remote(""), &config);
    app.screen = Screen::Browser;

    assert_eq!(app.panes[1].vfs.scheme(), "ftp", "the fixture is connected");

    app.handle(Action::ShowConnections);

    match &app.overlay {
        Overlay::Question(question) => {
            assert!(
                question.text.contains("Close the connection"),
                "unexpected question: {:?}",
                question.text
            );
            assert!(matches!(question.on_yes, Pending::LeaveConnection));
        }
        other => panic!("expected a confirmation, got {other:?}"),
    }
    assert_eq!(
        app.screen,
        Screen::Browser,
        "asking must not already have left"
    );

    // Answering yes ends the session: the remote pane is replaced, not just
    // covered by another screen.
    app.handle(Action::Apply);
    assert_eq!(app.screen, Screen::Bookmarks);
    assert_eq!(
        app.panes[1].vfs.scheme(),
        "local",
        "the connection must actually be closed, since that is what was asked"
    );
}

// `a_remote_file_is_not_handed_to_the_desktop` lived here and is gone: the
// refusal it pinned was removed deliberately. A remote file is now fetched
// to a scratch directory and handed over, with the copy retained until
// lazysync exits -- see tests/sftp.rs, where the fetch and the cleanup are
// both asserted, and src/app.rs `local_copy_for` for why the lifetime is
// what it is.

// ── The hang ─────────────────────────────────────────────────────────────

/// A server that answers every command and then goes silent on the data
/// connection.
///
/// This is the exact shape of the failure that used to freeze lazysync until
/// the process was killed. Nothing about it looks broken: the control channel
/// is polite, `PASV` names a port, the data connection is *accepted* -- so the
/// TCP handshake completes and the client has no reason to suspect anything --
/// and then not one byte is ever sent on it. A blocking read on that socket,
/// with no timeout, never returns.
///
/// A firewall that drops a passive port range while leaving port 21 alone
/// behaves this way, and so does an FTPS server that will not negotiate TLS on
/// its data channel.
fn deaf_data_server() -> u16 {
    use std::{
        io::{BufRead, BufReader, Write},
        net::{TcpListener, TcpStream},
        thread,
    };

    let listener = TcpListener::bind("127.0.0.1:0").expect("bind a mock server");
    let port = listener.local_addr().unwrap().port();

    thread::spawn(move || {
        let Ok((control, _)) = listener.accept() else {
            return;
        };
        let mut out = control.try_clone().expect("clone the control socket");
        let mut lines = BufReader::new(control);

        fn say(out: &mut TcpStream, line: &str) {
            let _ = write!(out, "{line}\r\n");
            let _ = out.flush();
        }

        say(&mut out, "220 deaf-data mock ready");

        // Held open deliberately. Dropping either would close the data
        // connection, and a closed connection is an honest end-of-listing --
        // the whole point here is one that stays open and says nothing.
        let mut pending: Option<TcpListener> = None;
        let mut accepted: Vec<TcpStream> = Vec::new();

        let mut line = String::new();
        while lines.read_line(&mut line).is_ok_and(|read| read > 0) {
            let command = line.trim_end().to_uppercase();
            line.clear();

            match command.split_whitespace().next().unwrap_or_default() {
                "USER" => say(&mut out, "331 password please"),
                "PASS" => say(&mut out, "230 logged in"),
                // MLSD advertised, so the listing takes the same route it
                // takes against the server this was reported from.
                "FEAT" => say(&mut out, "211-Features\r\n MLSD\r\n211 End"),
                "TYPE" | "OPTS" | "ABOR" => say(&mut out, "200 ok"),
                "PWD" => say(&mut out, "257 \"/\" is the current directory"),
                "QUIT" => {
                    say(&mut out, "221 goodbye");
                    return;
                }
                "PASV" => {
                    let data = TcpListener::bind("127.0.0.1:0").expect("bind a data port");
                    let assigned = data.local_addr().unwrap().port();
                    pending = Some(data);
                    say(
                        &mut out,
                        &format!(
                            "227 Entering Passive Mode (127,0,0,1,{},{})",
                            assigned >> 8,
                            assigned & 0xff
                        ),
                    );
                }
                "MLSD" | "LIST" | "NLST" => {
                    say(&mut out, "150 here it comes");
                    // Accept and hold. No listing, no close, no `226`.
                    if let Some(data) = pending.take() {
                        if let Ok((stream, _)) = data.accept() {
                            accepted.push(stream);
                        }
                    }
                }
                _ => say(&mut out, "502 not implemented"),
            }
        }
    });

    port
}

/// A server that completes the TCP handshake and then never greets.
///
/// The failure as it actually happened, reduced: server266.com accepted
/// connections on port 21 and sent nothing -- not a `220`, not a `421`, not a
/// FIN -- for minutes at a stretch, while port 443 on the same host answered
/// instantly. Measured with a bare socket, so it was the server and not
/// lazysync; what was lazysync's was waiting for ever.
///
/// The listener is held so the connection stays established rather than being
/// refused, which is the whole difficulty: a refusal is an answer.
fn silent_server() -> u16 {
    use std::{net::TcpListener, thread};

    let listener = TcpListener::bind("127.0.0.1:0").expect("bind a mock server");
    let port = listener.local_addr().unwrap().port();

    thread::spawn(move || {
        let Ok((control, _)) = listener.accept() else {
            return;
        };
        // Parked, not dropped. Dropping it would close the connection, which
        // is an honest end and not what is being reproduced.
        thread::sleep(Duration::from_secs(60));
        drop(control);
    });

    port
}

/// Opening a connection to a server that never greets has to **end**.
///
/// Like the listing test below, the elapsed time is the assertion. Without
/// the deadline in `connect_within` this does not fail, it hangs -- and it
/// hung on the main thread, so the whole application went with it: no
/// repaint, no key accepted, nothing to press. The greeting is read inside
/// `FtpFs::connect`, before any handle exists to set a socket timeout on,
/// which is why this one needs a deadline rather than a `setsockopt`.
#[test]
fn opening_a_server_that_never_greets_gives_up_instead_of_hanging() {
    let stall = Duration::from_millis(300);

    let mut target = Target::new(Protocol::Ftp, "127.0.0.1");
    target.port = Some(silent_server());
    target.username = Some("anyone".into());

    let started = std::time::Instant::now();
    let opened = ftp::open(&target, Some(&Secret::new("anything")), Some(stall));
    let elapsed = started.elapsed();

    let error = opened
        .err()
        .expect("a server that never greets must not produce a session");
    let message = error.to_string();
    assert!(
        message.contains("127.0.0.1"),
        "the error has to name the host that hung: {message}"
    );

    // The lower bound keeps the test honest, as in the listing test: an error
    // faster than the deadline did not come from the stall.
    assert!(
        elapsed >= stall,
        "open failed in {elapsed:?}, before the server could stall; this test is \
         no longer exercising the hang"
    );
    assert!(
        elapsed < stall * 20,
        "open took {elapsed:?}; a bounded wait is the whole point"
    );
}

/// The regression test for the freeze: a listing against a server that has
/// stopped talking has to **end**.
///
/// The assertion that matters is the elapsed time. Without a timeout on the
/// data socket this test does not fail -- it hangs for ever, which is exactly
/// what the application did, and is why the bound is checked rather than just
/// the error.
#[test]
fn a_listing_against_a_silent_data_channel_gives_up_instead_of_hanging() {
    let stall = Duration::from_millis(400);

    let mut target = Target::new(Protocol::Ftp, "127.0.0.1");
    target.port = Some(deaf_data_server());
    target.username = Some("anyone".into());

    // Connecting is fine: nothing in it touches the data channel.
    let mut fs = ftp::open(&target, Some(&Secret::new("anything")), Some(stall))
        .expect("the control channel answers normally");

    let started = std::time::Instant::now();
    let listed = fs.list(Path::new("/"));
    let elapsed = started.elapsed();

    assert!(
        listed.is_err(),
        "a server that sent no listing must not be reported as an empty directory"
    );

    // The lower bound keeps this test honest. An error returned faster than
    // one stall window did not come from the data channel going quiet -- it
    // came from the mock being wrong about something -- and a test that
    // passes for the wrong reason would not notice the timeout being removed.
    assert!(
        elapsed >= stall,
        "the listing failed in {elapsed:?}, before the data channel could stall; \
         this test is no longer exercising the hang"
    );

    // Generous, because lazysync tries MLSD and then falls back to LIST, and
    // each attempt is entitled to its own stall window. What is being pinned
    // is that the total is bounded at all.
    assert!(
        elapsed < stall * 20,
        "the listing took {elapsed:?}; a bounded wait is the whole point"
    );
}

/// And the same server must not wedge the *application*: the pane hands the
/// backend to a worker thread, so the wait happens off the thread that draws.
///
/// Pinned here rather than in `browser::pane`'s unit tests because this is the
/// real backend against a real socket -- the unit tests use a gate, which
/// proves the mechanism but not that this particular hang goes through it.
#[test]
fn a_pane_over_a_silent_server_keeps_drawing_while_it_waits() {
    use lazysync::{
        browser::{Pane, PaneState},
        config::Config,
        vfs::Vfs,
    };

    let stall = Duration::from_millis(400);

    let mut target = Target::new(Protocol::Ftp, "127.0.0.1");
    target.port = Some(deaf_data_server());
    target.username = Some("anyone".into());

    let fs = ftp::open(&target, Some(&Secret::new("anything")), Some(stall))
        .expect("the control channel answers normally");

    // `Pane::new` lists inline, which is safe before there is a screen; that
    // first listing is the one that eats the stall window.
    let mut pane = Pane::new(
        Box::new(fs) as Box<dyn Vfs>,
        PathBuf::from("/"),
        &Config::default(),
    );

    pane.request_reload();
    let started = std::time::Instant::now();
    pane.begin_reload();
    let returned = started.elapsed();

    assert!(
        pane.is_listing(),
        "the backend should be out at the server, not blocking here"
    );
    assert_eq!(pane.state, PaneState::Listing);
    assert!(
        returned < stall / 2,
        "starting the listing took {returned:?}; it is supposed to hand off and return"
    );

    // The pane still has to be drawable while the backend is away: the title
    // asks for both of these on every frame.
    assert_eq!(pane.vfs.scheme(), "ftp");
    assert_eq!(pane.vfs.display_path(Path::new("/www")), "127.0.0.1:/www");

    while !pane.collect_reload() {
        std::thread::yield_now();
    }

    assert!(
        matches!(pane.state, PaneState::Failed(_)),
        "the listing ended in a reported failure, not in silence: {:?}",
        pane.state
    );
}

// ── Dotfiles, which `LIST` does not admit to ─────────────────────────────
//
// These run against the two servers that actually hide them: the one with
// MLSD and an `ls`-style LIST, which is what ProFTPD and friends do, and the
// pre-RFC-3659 one where `LIST -a` is the only way to ask. Against the stock
// pyftpdlib they would pass whether or not the client asked the right
// question, which is how this bug reached a release with dotfile tests
// already in the suite.

/// Every session that hides dotfiles from a plain `LIST`, by name.
fn hiding_servers(server: &Server) -> Vec<(&'static str, lazysync::vfs::RemoteAdapter)> {
    let mut sessions = Vec::new();
    if let Some(fs) = server.open_ls_listing() {
        sessions.push(("MLSD with an ls-style LIST", fs));
    }
    if let Some(fs) = server.open_legacy() {
        sessions.push(("no MLSD, LIST -a only", fs));
    }
    sessions
}

/// A dotfile directory has to be recognisable as a directory.
///
/// `remotefs-ftp` implements `stat` by listing the *parent* and finding the
/// entry in it, with a plain `LIST`. So `.zed` was drawn in the pane by
/// `MLSD` and reported as absent by everything that asked about it alone --
/// and the delete path chooses between `DELE` and `RMD` with exactly this.
#[test]
fn a_dotfile_directory_is_seen_as_a_directory() {
    let server = server!();
    std::fs::create_dir(server.root.join(".zed")).expect("make a dotfile directory");

    for (which, mut fs) in hiding_servers(&server) {
        assert!(
            fs.is_dir(&server.remote(".zed")),
            "{which}: a dotfile directory that is listed must not be invisible to is_dir"
        );

        let entry = fs.stat(&server.remote(".zed")).expect("stat a dotfile");
        assert_eq!(entry.kind, EntryKind::Dir, "{which}");
    }
}

/// And deleting it has to work.
///
/// The reported failure: `deleted 0, failed: .zed: removing /private/.zed
/// does not exist`, about a directory sitting in the pane above the message.
#[test]
fn a_dotfile_directory_can_be_deleted() {
    let server = server!();

    for (which, mut fs) in hiding_servers(&server) {
        let name = format!(".zed-{}", which.len());
        std::fs::create_dir(server.root.join(&name)).expect("make it");
        std::fs::write(server.root.join(&name).join("settings.json"), b"{}").expect("fill it");

        fs.remove_dir_all(&server.remote(&name))
            .unwrap_or_else(|e| panic!("{which}: a directory that is listed can be deleted: {e}"));

        assert!(
            !server.root.join(&name).exists(),
            "{which}: it should be gone from the server's disk"
        );
    }
}

/// The worse half of the same bug: a directory whose *contents* include a
/// dotfile.
///
/// `remotefs`'s recursion lists with `LIST` at every level, so it would have
/// deleted every child the server was willing to admit to and then failed the
/// `RMD` on a directory the server still considered non-empty -- a
/// half-emptied directory, and an error naming the wrong problem.
#[test]
fn deleting_a_directory_takes_the_dotfiles_inside_it_too() {
    let server = server!();

    for (which, mut fs) in hiding_servers(&server) {
        let name = format!("doomed-{}", which.len());
        let root = server.root.join(&name);

        std::fs::create_dir(&root).expect("make it");
        std::fs::write(root.join(".htaccess"), b"deny from all").expect("a dotfile");
        std::fs::write(root.join("index.html"), b"<p>hi").expect("an ordinary file");
        std::fs::create_dir(root.join(".git")).expect("a dotfile directory");
        std::fs::write(root.join(".git/HEAD"), b"ref:").expect("inside it");

        fs.remove_dir_all(&server.remote(&name))
            .unwrap_or_else(|e| panic!("{which}: the whole tree goes, dotfiles and all: {e}"));

        assert!(
            !root.exists(),
            "{which}: nothing should be left behind, found {:?}",
            std::fs::read_dir(&root)
                .map(|entries| entries.flatten().map(|e| e.file_name()).collect::<Vec<_>>())
        );
    }
}

/// A directory the parent lists and the server will not open must not kill
/// the session.
///
/// The reported shape: a mirror of a 23-directory tree died part way through
/// planning with "the connection dropped", and the log showed why. An entry
/// -- a dangling symlink, in that case -- was in its parent's `MLSD`, so the
/// walk descended into it; `MLSD` of it answered `550 No such file or
/// directory`; that was read as "this server cannot answer, ask another way",
/// and the `LIST` that followed was refused *after* the data connection had
/// been accepted. `remotefs-ftp` reads a 450 at completion as a control
/// channel out of step and marks the whole session unusable, so every
/// directory after that one failed too -- which is what reached the screen.
///
/// So the first refusal is kept: the server said it is not there, and asking
/// again cannot make it there.
#[test]
fn a_directory_that_cannot_be_opened_does_not_kill_the_session() {
    let server = server!();
    let mut fs = server.open();

    use std::os::unix::fs::PermissionsExt;

    let served = server.work.join("root");
    let real = served.join("survives");
    std::fs::create_dir_all(&real).unwrap();
    std::fs::write(real.join("inside.txt"), b"still here").unwrap();

    // Listed by its parent, and not openable. A directory with no permission
    // bits is the version of this a fixture can produce on demand; the one
    // that was reported was a dangling symlink, and the server answers both
    // the same way -- a refusal of the path, not of the command.
    let shut = served.join("shut");
    std::fs::create_dir_all(&shut).unwrap();
    std::fs::set_permissions(&shut, std::fs::Permissions::from_mode(0o000)).unwrap();

    let listed = fs.list(&server.remote("")).expect("the parent still lists");
    assert!(
        listed.iter().any(|entry| entry.name == "shut"),
        "the fixture has to produce the case: {listed:?}"
    );

    let refused = fs.list(&server.remote("shut"));
    assert!(
        refused.is_err(),
        "a directory that is not there is not an empty one"
    );

    // The session has to survive it. This is the assertion the bug was
    // about: before the fix, everything after the refusal failed with "the
    // control connection is unusable", whatever it was about.
    let after = fs
        .list(&server.remote("survives"))
        .expect("the session is still usable after a refused listing");
    assert!(
        after.iter().any(|entry| entry.name == "inside.txt"),
        "and it still lists what is there: {after:?}"
    );
}

/// A mock of the server this was reported from: `MLSD` of a path it will not
/// open is refused `550`, and a `LIST` of the same path is accepted and then
/// refused at completion with `450`.
///
/// That second shape is the one that matters, and no fixture produces it on
/// demand: `remotefs-ftp` reads a refusal *after* the data connection has
/// been accepted as a control channel out of step, and marks the whole
/// session unusable. Every call after it fails, whatever it is about.
///
/// Returns the port and a counter of the `LIST` commands it was sent.
fn refuses_one_path_server() -> (u16, std::sync::Arc<AtomicUsize>) {
    use std::{
        io::{BufRead, BufReader, Write},
        net::{TcpListener, TcpStream},
        sync::Arc,
        thread,
    };

    let listener = TcpListener::bind("127.0.0.1:0").expect("bind a mock server");
    let port = listener.local_addr().unwrap().port();
    let lists = Arc::new(AtomicUsize::new(0));
    let counted = Arc::clone(&lists);

    thread::spawn(move || {
        let Ok((control, _)) = listener.accept() else {
            return;
        };
        let mut out = control.try_clone().expect("clone the control socket");
        let mut lines = BufReader::new(control);

        fn say(out: &mut TcpStream, line: &str) {
            let _ = write!(out, "{line}\r\n");
            let _ = out.flush();
        }

        say(&mut out, "220 refuses-one-path mock ready");

        let mut pending: Option<TcpListener> = None;
        let mut line = String::new();

        while lines.read_line(&mut line).is_ok_and(|read| read > 0) {
            let raw = line.trim_end().to_owned();
            let command = raw.to_uppercase();
            line.clear();

            match command.split_whitespace().next().unwrap_or_default() {
                "USER" => say(&mut out, "331 password please"),
                "PASS" => say(&mut out, "230 logged in"),
                "FEAT" => say(&mut out, "211-Features\r\n MLSD\r\n211 End"),
                "TYPE" | "OPTS" | "ABOR" => say(&mut out, "200 ok"),
                "PWD" => say(&mut out, "257 \"/\" is the current directory"),
                "QUIT" => {
                    say(&mut out, "221 goodbye");
                    return;
                }
                "PASV" => {
                    let data = TcpListener::bind("127.0.0.1:0").expect("bind a data port");
                    let assigned = data.local_addr().unwrap().port();
                    pending = Some(data);
                    say(
                        &mut out,
                        &format!(
                            "227 Entering Passive Mode (127,0,0,1,{},{})",
                            assigned >> 8,
                            assigned & 0xff
                        ),
                    );
                }
                // Refused outright, on the control channel. This one is
                // harmless on its own: nothing has been opened yet.
                "MLSD" => say(&mut out, "550 /shut: No such file or directory"),
                // And this is the one that kills the session. The data
                // connection is accepted first, so the refusal lands at
                // completion rather than instead of the transfer.
                "LIST" | "NLST" => {
                    counted.fetch_add(1, Ordering::Relaxed);
                    say(&mut out, "150 here it comes");
                    if let Some(data) = pending.take() {
                        drop(data.accept());
                    }
                    say(&mut out, "450 /shut: No such file or directory");
                }
                _ => say(&mut out, "502 not implemented"),
            }
        }
    });

    (port, lists)
}

/// A path the server has already refused is not asked about again.
///
/// The reported failure: planning a mirror walked into a directory the server
/// would not open, and the fallback `LIST` -- sent because a refusal was read
/// as "this server cannot answer, try another way" -- was refused at
/// completion. `remotefs-ftp` marked the session unusable, every later
/// listing failed with "the control connection is unusable", and the walk
/// reported "the connection dropped" against a connection that was fine.
///
/// A refusal of the *path* is an answer. Only a refusal of the *command* --
/// a server with no `MLSD` -- is worth asking another way.
#[test]
fn a_refused_listing_is_not_asked_again_with_the_command_that_kills_the_session() {
    let (port, lists) = refuses_one_path_server();

    let mut target = Target::new(Protocol::Ftp, "127.0.0.1");
    target.port = Some(port);
    target.username = Some("anyone".into());

    let mut fs = ftp::open(&target, Some(&Secret::new("anything")), timeout())
        .expect("the mock answers a login");

    let refused = fs.list(Path::new("/shut"));

    assert!(
        refused.is_err(),
        "a directory the server refuses is not an empty one"
    );
    assert_eq!(
        lists.load(Ordering::Relaxed),
        0,
        "the refusal was an answer; asking again with LIST is what costs the session"
    );
}
