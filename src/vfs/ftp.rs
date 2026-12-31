//! FTP and FTPS.
//!
//! Thin, because [`super::remote::RemoteAdapter`] does everything that is not
//! protocol-specific. What is left is the connection itself and one honest
//! admission about what FTP cannot do.
//!
//! **FTP cannot reliably set a modification time.** `MDTM` reads one and
//! `MFMT` writes one, but neither is in the base protocol and plenty of
//! servers implement only the first. [`Protocol::capabilities`] therefore
//! reports `set_mtime: false`.
//!
//! That one flag has more consequence than it looks. A file uploaded over FTP
//! carries the time it was *uploaded*, which never matches its source, so
//! comparing the two timestamps would mark the whole tree as changed on every
//! single run, for ever. `sync::compare` keys its rule off `set_mtime` for
//! exactly this reason: against a destination that cannot preserve times,
//! `size_mtime` degrades to a size comparison and the window says so per row
//! (`same size, times not kept`) rather than implying a check it did not make.
//! `tests/ftp.rs` pins both halves against a real server.
//!
//! **Listings go out as `MLSD` where the server has it.** `remotefs-ftp`
//! only ever sends `LIST`, which servers answer with something very like
//! `ls -l` -- and `ls` hides dotfiles, so a `.htaccess` never arrived to be
//! shown however `show_hidden` was set. `MLSD` is RFC 3659's machine-readable
//! listing: no `ls`, no hiding, and timestamps exact to the second instead of
//! a date that loses the clock on anything older than six months.
//!
//! A server with no `MLSD` is asked the old way instead, with `LIST -a` --
//! what FileZilla's "force showing hidden files" and lftp's
//! `ftp:list-options -a` send. Plain `LIST` is the last fallback, so a server
//! that answers neither lists exactly what it always did. [`list_mlsd`],
//! [`list_all`] and [`stat_mlst`] have the detail, including why the listing
//! and the stat had to change together.
//!
//! **FTPS here is *explicit* FTPS**: connect in the clear on the ordinary FTP
//! port and send `AUTH TLS` before authenticating, which is what RFC 4217
//! specifies and what `suppaftp`'s `into_secure` performs. It is not implicit
//! FTPS on port 990, where TLS starts before a byte of FTP is spoken -- hence
//! [`Protocol::default_port`] giving 21 for both.
//!
//! Plain `ftp` is never silently upgraded. Probing for `AUTH TLS` and taking
//! it if offered would make `ftp://` sometimes encrypted and sometimes not,
//! with nothing on screen distinguishing the two. Ask for `ftps://` and you
//! get TLS or an error. Certificates are verified against the webpki root
//! store with no accept-invalid-certs escape hatch: an FTPS session that
//! trusts anything is worse than a plaintext one, because it looks safe.
//!
//! **Every socket gets a stall timeout**, which is the one thing standing
//! between a sulking server and a hang that lasts until the process is
//! killed. The data connection is the dangerous one: `PASV` names a port, the
//! client connects to it, the handshake completes -- and then the server says
//! nothing, for ever. Nothing in that sequence looks like a failure, so a
//! blocking read on it simply never returns. A firewall that drops the
//! passive port range while leaving port 21 alone produces it, and so does an
//! FTPS server that will not negotiate TLS on the data channel. See
//! [`passive_socket`] for where the timeout is fitted, and
//! `config::Connection::timeout_secs` for the knob.
//!
//! **Opening the session is the one socket operation this crate cannot fit a
//! timeout to**, which is why it gets a deadline instead -- see
//! [`connect_within`]. `remotefs_ftp::FtpFs::connect` calls
//! `FtpStream::connect(host:port)` with no deadline of any kind, and reading
//! the server's `220` greeting happens inside it, before any handle to the
//! socket exists to call `setsockopt` on. A server that completes the TCP
//! handshake and then never greets therefore blocked for ever. That is not a
//! hypothetical: server266.com did it for minutes at a time, accepting the
//! connection and sending nothing, while port 443 on the same host answered
//! instantly.

use std::{
    net::{SocketAddr, TcpStream},
    path::{Path, PathBuf},
    sync::mpsc,
    time::Duration,
};

use remotefs::{
    fs::{FileType, Metadata, UnixPex},
    File, RemoteFs,
};
use remotefs_ftp::FtpFs;
use suppaftp::list::{File as ListedFile, ListParser, PosixPexQuery};
use suppaftp::{FtpError, FtpResult};

use super::{
    remote::{self, RemoteAdapter},
    VfsError,
};
use crate::connection::{Protocol, Secret, Target};

/// How much longer than a data socket the control connection may go silent.
///
/// The control channel is where the completion reply lands *after* a transfer
/// has finished, and a server can take a long time over it: a large upload to
/// shared hosting is followed by an fsync, a quota recalculation and often a
/// virus scan before `226` comes back. Timing that read out would report a
/// transfer that in fact succeeded as having failed, which is the worst
/// outcome available -- strictly worse than waiting.
///
/// So the data channel gets the configured timeout and the control channel
/// gets four times it. Both are still finite, which is what matters: a
/// genuinely dead control connection is also a hang, and it is the one the
/// keepalive would otherwise sit on for ever.
const CONTROL_TIMEOUT_FACTOR: u32 = 4;

/// Connect to an FTP or FTPS server.
///
/// `timeout` is how long any one socket may go silent before the operation on
/// it fails; `None` waits for ever, which is what FTP does by default and the
/// reason a frozen data channel used to freeze the application with it.
pub fn open(
    target: &Target,
    secret: Option<&Secret>,
    timeout: Option<Duration>,
) -> Result<RemoteAdapter, VfsError> {
    if !matches!(target.protocol, Protocol::Ftp | Protocol::Ftps) {
        return Err(VfsError::Unsupported(format!(
            "{} is not an FTP protocol",
            target.protocol
        )));
    }

    let mut client = FtpFs::new(&target.host, target.port_or_default());

    // Anonymous is the documented default when no username is given, and it
    // is what a bare `ftp://host/pub` is asking for.
    match &target.username {
        Some(username) => {
            client = client.username(username);
            if let Some(secret) = secret.filter(|s| !s.is_empty()) {
                client = client.password(secret.expose());
            }
        }
        None => {
            client = client.username("anonymous").password("anonymous@");
        }
    }

    // Passive mode: active requires the server to open a connection back to
    // the client, which fails behind almost any NAT or firewall.
    client = client.passive_mode();

    // Build the data socket ourselves, so it can be given a timeout before a
    // single byte goes over it. suppaftp's own builder is a plain
    // `TcpStream::connect` with no deadline of any kind, and the stream it
    // returns is what every listing and every transfer then reads from.
    if let Some(timeout) = timeout {
        client = client.passive_stream_builder(move |address| passive_socket(address, timeout));
    }

    if matches!(target.protocol, Protocol::Ftps) {
        // Explicit FTPS: `AUTH TLS` on the ordinary port, verified against the
        // webpki root store. No accept-invalid-certs escape hatch is exposed
        // -- see the module docs.
        client = client.secure();
    }

    // Connected here rather than through the adapter, because the working
    // directory can only be read off the concrete `FtpFs`. `RemoteFs` has no
    // `pwd`, and `stream()` -- the only route to one -- needs a live client,
    // which the adapter has already boxed behind `dyn`.
    //
    // Given a deadline rather than called directly, because the greeting read
    // inside it cannot be given a timeout -- see the module docs and
    // [`connect_within`].
    let mut client = connect_within(client, target, timeout)?;

    // The control socket exists only once the session is open, so its timeout
    // cannot be part of the builder above. Under TLS this still reaches the
    // `TcpStream` underneath, which is the one that blocks.
    if let Some(timeout) = timeout {
        set_control_timeout(&mut client, timeout * CONTROL_TIMEOUT_FACTOR);
    }

    // FTP has a working directory, and a login usually lands in the account's
    // own. Asking for it means `ftp://host` opens somewhere useful rather than
    // at `/`, which on a shared server is often not even listable.
    //
    // The filter matters: a server that answers `PWD` with a relative path
    // would otherwise give a "home" interpreted against wherever the session
    // later wandered, and `GoHome` would land somewhere different each time.
    let home = client
        .stream()
        .and_then(|stream| stream.pwd().ok())
        .map(PathBuf::from)
        .filter(|path| path.is_absolute());

    // Asked once, here, while the client is still concrete and the control
    // connection is certainly idle.
    let mlsd = supports_mlsd(&mut client);
    tracing::debug!(
        "{} lists with {}",
        target.host_port(),
        if mlsd { "MLSD" } else { "LIST" }
    );

    Ok(RemoteAdapter::ftp(client, mlsd, target.clone(), home))
}

/// Whether the server offers `MLSD`, asked once at connect time.
///
/// `FEAT` is a single round trip and the answer cannot change mid-session, so
/// asking per listing would be a question already answered. A server that
/// does not answer `FEAT` at all is treated as not having it, which is the
/// safe way round: the old `LIST` path still works.
///
/// **`MLST` is the line to look for.** RFC 3659 gives the pair a single
/// feature line -- `MLST type*;size*;modify*;...`, naming the facts the
/// server can report -- and that one line answers for `MLSD` too. Checking
/// for the literal string `MLSD` finds nothing on a server that has it:
/// pyftpdlib, ProFTPD and vsftpd all advertise only `MLST`, so the first
/// version of this check quietly left every listing on `LIST`.
fn supports_mlsd(client: &mut FtpFs) -> bool {
    client
        .stream()
        .and_then(|stream| stream.feat().ok())
        .is_some_and(|features| {
            features
                .keys()
                .any(|name| name.eq_ignore_ascii_case("MLST") || name.eq_ignore_ascii_case("MLSD"))
        })
}

/// List a directory with `MLSD`, or `None` to fall back to `LIST`.
///
/// **This is how dotfiles arrive.** `remotefs-ftp` lists with `LIST`, which
/// servers answer by running something very like `ls -l` -- and `ls` omits
/// dotfiles unless asked. A `.htaccess` therefore never reached lazysync at
/// all, and `show_hidden` could only filter a list it was never in. `MLSD`
/// (RFC 3659) is the machine-readable listing: no `ls`, no hiding, which is
/// why FileZilla shows the same file lazysync could not.
///
/// It is better in a second way that matters to sync. `LIST` gives a
/// human-readable date with no year on recent files and no clock on old ones;
/// `MLSD` gives `modify=YYYYMMDDHHMMSS`. A comparison against a timestamp
/// rounded to the nearest minute -- or to midnight -- is a comparison that
/// re-copies files nothing has touched.
///
/// `None` means "ask the old way": the server has no `MLSD`, the control
/// connection is busy with a transfer, or a line came back in a shape this
/// cannot read. None of those is worth failing a listing over when `LIST`
/// still works, so they are not errors.
/// List a directory with `MLSD`.
///
/// `None` means "this did not answer the question" -- no `MLSD`, a busy
/// control channel, a line that will not parse -- and the caller asks another
/// way. `Some(Err(..))` means the server answered, and the answer was that
/// the path is not there.
///
/// **Keeping that refusal is the difference between one failed listing and a
/// dead session**, and it is the same trap `stat_mlst` was taught to avoid.
/// A `550 No such file or directory` used to fall through to `LIST`, whose
/// refusal arrives *after* the data connection has been accepted -- a 450 at
/// completion -- which `remotefs-ftp` reads as a control channel out of step
/// and answers by marking the whole session unusable. Every call after that
/// fails, whatever it is about, which is what a walk reports as "the
/// connection dropped".
///
/// It is not hypothetical: a directory that a parent listing shows and a
/// direct listing refuses -- a dangling symlink, or something deleted between
/// the two commands -- killed the connection in the middle of planning a
/// mirror of a tree with 23 directories in it.
pub(super) fn list_mlsd(client: &mut FtpFs, path: &Path) -> Option<Result<Vec<File>, VfsError>> {
    // Every `None` below is logged, because this is a silent fallback: when
    // it happens the listing still arrives, just without the dotfiles, and
    // "the file I can see in FileZilla is missing" is not a symptom that
    // points at the command that was sent.
    let remote = path.to_str()?;

    let Some(stream) = client.stream() else {
        tracing::debug!("MLSD of {remote} skipped: the control connection is busy");
        return None;
    };

    let lines = match stream.mlsd(Some(remote)) {
        Ok(lines) => lines,
        Err(e) if remote::reply_says_missing(&e) => {
            tracing::debug!("MLSD of {remote}: the server says it is not there");
            return Some(Err(VfsError::NotFound(path.display().to_string())));
        }
        // Refused for some other reason -- permission, most often. Still an
        // answer *about this path*, so it ends the question here rather than
        // being asked again with the data command that kills the session.
        Err(e) if remote::reply_refuses_path(&e) => {
            tracing::debug!("MLSD of {remote} refused ({e})");
            return Some(Err(VfsError::Protocol {
                context: format!("listing {remote}"),
                message: e.to_string(),
            }));
        }
        // About `MLSD` itself -- a server that does not have it -- which is
        // exactly what the fallback is for.
        Err(e) => {
            tracing::debug!("MLSD of {remote} refused ({e}); falling back to LIST");
            return None;
        }
    };

    let mut files = Vec::with_capacity(lines.len());
    for line in lines {
        // `.` and `..` are facts about the directory, not things in it.
        //
        // Read off the raw line rather than from a parsed entry, because the
        // `..` line is one of the lines most likely not to parse: a parent
        // directory is often sticky, and `UNIX.mode=01755` is five digits.
        // Discarding it after parsing meant failing on a line whose only
        // destination was the bin.
        if matches!(mlsd_name(&line), "." | "..") {
            continue;
        }

        // A line this cannot read fails the whole listing rather than being
        // dropped: one skipped line is one file silently missing, which is
        // the bug this function exists to fix.
        let Some(entry) = parse_mlsd_line(&line) else {
            tracing::debug!("MLSD of {remote} gave a line this cannot read: {line:?}");
            return None;
        };

        files.push(convert_listed(path.join(entry.name()), &entry));
    }

    tracing::debug!("MLSD of {remote} listed {} entries", files.len());
    Some(Ok(files))
}

/// The name an `MLSD` line ends with, without parsing the facts in front of
/// it.
///
/// RFC 3659 puts a single space between the fact string and the pathname, and
/// the facts themselves contain no spaces, so the first `"; "` is the
/// boundary. A name containing one is still returned whole, since everything
/// after that first separator is the name.
fn mlsd_name(line: &str) -> &str {
    line.split_once("; ").map_or("", |(_, name)| name)
}

/// Parse one `MLSD` line, surviving a mode suppaftp will not take.
///
/// suppaftp rejects a five-digit `UNIX.mode` outright -- the whole line, not
/// the fact. `01755` on a sticky directory and `02775` on a setgid one are
/// both entirely ordinary, and on shared hosting the latter is the norm for
/// anything group-writable. Since one unreadable line sends the whole
/// directory back to `LIST`, a single setgid folder was enough to make every
/// dotfile in it vanish again.
///
/// The mode is optional in `MLSD` and lazysync only displays it, so dropping
/// that one fact and re-parsing keeps the entry, its name, its size and its
/// timestamp. Losing the permission bits of one row is a far smaller lie than
/// losing every dotfile in the directory.
fn parse_mlsd_line(line: &str) -> Option<ListedFile> {
    if let Ok(entry) = ListParser::parse_mlsd(line) {
        return Some(entry);
    }

    let without_mode = strip_fact(line, "unix.mode");
    let entry = ListParser::parse_mlsd(&without_mode).ok()?;
    tracing::debug!("dropped an unreadable mode from {:?}", mlsd_name(line));
    Some(entry)
}

/// One `MLSD` line with a single fact removed, by case-insensitive name.
fn strip_fact(line: &str, fact: &str) -> String {
    let Some((facts, name)) = line.split_once("; ") else {
        return line.to_owned();
    };

    let kept: String = facts
        .split_terminator(';')
        .filter(|entry| {
            !entry
                .split_once('=')
                .is_some_and(|(key, _)| key.trim().eq_ignore_ascii_case(fact))
        })
        .map(|entry| format!("{entry};"))
        .collect();

    format!("{kept} {name}")
}

/// List a directory with `LIST -a`, for a server with no `MLSD`.
///
/// The older half of the same problem. `LIST` is answered by running `ls`,
/// and `ls` hides dotfiles unless asked; `-a` is how every graphical client
/// asks -- FileZilla's "force showing hidden files", lftp's
/// `ftp:list-options -a`. Where [`list_mlsd`] is available it is better in
/// every way and this is never reached, so this exists for the servers that
/// predate RFC 3659 and the ones that never implemented it.
///
/// Two forms, because servers disagree about where the option may go:
///
/// 1. `LIST -a <path>` -- one round trip, and what a server that passes the
///    whole argument string to `ls` understands.
/// 2. `CWD <path>`, `LIST -a`, `CWD` back -- what FileZilla and lftp send,
///    and the only form a server that parses the argument itself will take.
///    pyftpdlib is one of those: it recognises `-a` alone and reads `-a
///    /path` as a filename, which is why `tests/ftp.rs` exercises this half.
///
/// `None` falls back to plain `LIST` through `remotefs-ftp`, whose parser is
/// stricter than this one about ambiguous names. That is the right direction
/// to fail in: a listing without dotfiles is incomplete, but a listing with a
/// misparsed name in it is wrong.
/// List a directory with `LIST -a`, for a server with no `MLSD`.
///
/// **Not the same contract as [`list_mlsd`]**, deliberately. That function
/// keeps a refusal, because what it sent was a path and the server's answer
/// is therefore about that path. What this sends is `-a /srv` -- one string,
/// which a server is equally entitled to read as a *filename*, and several
/// do. A `550 no such file` here may be about the directory or about the
/// flag, and the retry below is how the difference is found out. Keeping the
/// refusal would turn every such server into one whose directories do not
/// exist.
pub(super) fn list_all(client: &mut FtpFs, path: &Path) -> Option<Vec<File>> {
    let remote = path.to_str()?;
    let stream = client.stream()?;

    let lines = match stream.list(Some(&format!("-a {remote}"))) {
        Ok(lines) if !lines.is_empty() => lines,
        // Empty counts as a refusal rather than an empty directory: a server
        // that read `-a /srv` as a filename answers with nothing, and the
        // plain `LIST` that follows will report the directory either way.
        _ => {
            tracing::debug!("`LIST -a {remote}` gave nothing; trying it from inside the directory");

            let previous = stream.pwd().ok()?;
            stream.cwd(remote).ok()?;
            let lines = stream.list(Some("-a"));

            // Put the session back where it was found. lazysync sends
            // absolute paths, so this changes nothing it does -- but a
            // working directory left somewhere else is the kind of state that
            // makes the *next* bug impossible to reason about.
            if let Err(e) = stream.cwd(&previous) {
                tracing::debug!("could not return to {previous}: {e}");
            }

            match lines {
                Ok(lines) if !lines.is_empty() => lines,
                _ => return None,
            }
        }
    };

    let mut files = Vec::with_capacity(lines.len());
    for line in lines {
        // `ls -l` opens with a block count. It is not an entry.
        if files.is_empty() && is_total_line(&line) {
            continue;
        }

        let entry = line.parse::<ListedFile>().ok()?;
        if matches!(entry.name(), "." | "..") {
            continue;
        }

        // The parser splits the name off by whitespace, so a name with
        // leading spaces -- or a symlink arrow inside one -- can be cut in
        // the wrong place. A name that is not what the line ends with is a
        // name this cannot vouch for, and `remotefs-ftp`'s stricter parser
        // gets the directory instead.
        let tail = entry
            .symlink()
            .map_or_else(|| entry.name().to_owned(), |to| to.display().to_string());
        if !line.ends_with(&tail) {
            tracing::debug!("`LIST -a` line does not end with the name it parsed to: {line:?}");
            return None;
        }

        files.push(convert_listed(path.join(entry.name()), &entry));
    }

    tracing::debug!("`LIST -a` of {remote} listed {} entries", files.len());
    Some(files)
}

/// Whether a `LIST` line is `ls`'s leading block count rather than an entry.
fn is_total_line(line: &str) -> bool {
    line.strip_prefix("total ")
        .is_some_and(|count| !count.is_empty() && count.bytes().all(|b| b.is_ascii_digit()))
}

/// Stat one path with `MLST`, or `None` to fall back to the ordinary stat.
///
/// The twin of [`list_mlsd`], and it has to exist for a sharper reason than
/// symmetry. Before overwriting a file the executor re-stats it and compares
/// that against what the plan recorded, so that a transfer started before
/// somebody else's edit does not land on top of it. With the plan's timestamp
/// coming from `MLSD` -- exact to the second -- and the check's from `LIST` --
/// rounded to the minute, or to midnight on anything older than six months --
/// the two never agree, and *every* overwrite is skipped as stale. One `.`
/// out of place in which command answers makes the sync silently do nothing.
/// **A definite "it is not there" is kept rather than dropped**, which is the
/// difference between asking once and killing the session. `remotefs-ftp`'s
/// own stat lists the *parent* -- and when the parent does not exist, its
/// `LIST` is accepted and then refused at completion, which it reads as a
/// control channel out of sync and answers by marking the whole connection
/// unusable. Every call after that fails, whatever it is about.
///
/// So a reply that says the path is missing comes back as missing, and the
/// fallback is never reached. `None` means only "this did not answer the
/// question" -- no `MLST`, or a line that would not parse -- which is the one
/// case where asking the other way is worth it.
pub(super) fn stat_mlst(client: &mut FtpFs, path: &Path) -> Option<Result<File, VfsError>> {
    let remote = path.to_str()?;

    match client.stream()?.mlst(Some(remote)) {
        Ok(line) => {
            let entry = ListParser::parse_mlst(&line).ok()?;

            // `MLST` echoes the path it was asked about, which servers render
            // in their own way -- absolute, relative, sometimes normalised.
            // The caller knows which path it asked for, so that is the one
            // that comes back.
            Some(Ok(convert_listed(path.to_path_buf(), &entry)))
        }
        Err(e) if super::remote::reply_says_missing(&e) => {
            Some(Err(VfsError::NotFound(path.display().to_string())))
        }
        Err(e) => {
            tracing::debug!("MLST {}: {e}", path.display());
            None
        }
    }
}

/// Stat one path by listing its parent with `LIST -a`.
///
/// The fallback for a server with no `MLST`, and it exists for the same
/// reason [`list_all`] does. `remotefs`'s own stat already walks the parent
/// like this -- but with a plain `LIST`, which is `ls`, which hides dotfiles.
/// So on a pre-RFC-3659 server a `.htaccess` that `LIST -a` had just put on
/// screen was still reported as not existing by everything that asked about
/// it on its own, and deleting it failed naming a path in plain sight.
///
/// Costs exactly what the stat it replaces costs: one listing of the parent.
pub(super) fn stat_via_list_all(client: &mut FtpFs, path: &Path) -> Option<File> {
    let parent = path.parent()?;
    let name = path.file_name()?.to_str()?;

    list_all(client, parent)?
        .into_iter()
        .find(|file| file.name() == name)
}

/// One `MLSD` or `MLST` entry, in the shape the rest of the VFS speaks.
fn convert_listed(path: PathBuf, entry: &ListedFile) -> File {
    let file_type = if entry.is_symlink() {
        FileType::Symlink
    } else if entry.is_directory() {
        FileType::Directory
    } else {
        FileType::File
    };

    let mut metadata = Metadata::default()
        .file_type(file_type)
        .size(entry.size() as u64)
        .modified(entry.modified())
        .mode(unix_mode(entry));

    if let Some(uid) = entry.uid() {
        metadata = metadata.uid(uid);
    }
    if let Some(gid) = entry.gid() {
        metadata = metadata.gid(gid);
    }
    if let Some(target) = entry.symlink() {
        // Resolved against the directory the entry is in, as `LIST`'s own
        // conversion does: a relative target means nothing on its own.
        let parent = path.parent().unwrap_or(Path::new("/"));
        metadata = metadata.symlink(parent.join(target));
    }

    File::new(path, metadata)
}

/// The mode bits, rebuilt from the three permission triples.
///
/// `MLSD` carries them as `UNIX.mode` when the server bothers; suppaftp has
/// already turned that into its own triples, and this turns them back. A
/// server that sent no mode at all yields zeroes, which is what the `LIST`
/// path produces for the same case.
fn unix_mode(entry: &ListedFile) -> UnixPex {
    let bits = |who: PosixPexQuery| {
        u8::from(entry.can_read(who)) << 2
            | u8::from(entry.can_write(who)) << 1
            | u8::from(entry.can_execute(who))
    };

    UnixPex::from(
        u32::from(bits(PosixPexQuery::Owner)) << 6
            | u32::from(bits(PosixPexQuery::Group)) << 3
            | u32::from(bits(PosixPexQuery::Others)),
    )
}

/// Connect a passive data socket, with a deadline on every part of it.
///
/// Three separate timeouts, because a passive connection has three separate
/// ways to stall and the default for all of them is "wait":
///
/// * the connect, for a `PASV` port nothing is listening on -- an unanswered
///   SYN otherwise takes the kernel's own retry budget to give up on, which
///   on Linux is a shade over two minutes;
/// * the read, for the server that accepts and then says nothing, which is
///   the failure this whole function exists for;
/// * the write, for the one that accepts and then stops reading, which is how
///   an upload wedges rather than a listing.
///
/// These are *stall* timeouts, not deadlines on the transfer: each applies to
/// a single read or write, so a file that keeps moving can take all day.
fn passive_socket(address: SocketAddr, timeout: Duration) -> FtpResult<TcpStream> {
    let socket =
        TcpStream::connect_timeout(&address, timeout).map_err(FtpError::ConnectionError)?;
    socket
        .set_read_timeout(Some(timeout))
        .map_err(FtpError::ConnectionError)?;
    socket
        .set_write_timeout(Some(timeout))
        .map_err(FtpError::ConnectionError)?;
    Ok(socket)
}

/// Put a stall timeout on the control connection.
///
/// Best-effort: a socket that refuses `setsockopt` is still a usable session,
/// and refusing to connect over it would trade a rare hang for a certain
/// failure. The attempt is logged so the absence is not silent.
fn set_control_timeout(client: &mut FtpFs, timeout: Duration) {
    let Some(stream) = client.stream() else {
        return;
    };

    // Scoped: `get_ref` holds the control channel's lock for as long as the
    // guard lives, and everything after this wants to send a command.
    let applied = {
        let socket = stream.get_ref();
        socket
            .set_read_timeout(Some(timeout))
            .and_then(|()| socket.set_write_timeout(Some(timeout)))
    };

    if let Err(e) = applied {
        tracing::debug!("the control socket would not take a {timeout:?} timeout: {e}");
    }
}

/// How much longer than `timeout` the whole open may take.
///
/// The deadline below covers more than one round trip -- the TCP handshake,
/// the greeting, `AUTH TLS` and its handshake, `USER`, `PASS` -- where
/// `timeout` is written as the budget for *one* socket going quiet. Reusing
/// it unscaled would fail logins that are merely slow, which is the mistake
/// the control channel's own factor exists to avoid. The same number, for the
/// same reason.
const OPEN_TIMEOUT_FACTOR: u32 = CONTROL_TIMEOUT_FACTOR;

/// Open the session, or give up.
///
/// **Why a thread and not a socket option.** Every other socket in this module
/// is built here, so a timeout can be set on it before a byte moves.  The
/// control socket is not: `FtpFs::connect` calls `FtpStream::connect` itself,
/// reads the greeting, and only then is there a stream to call `setsockopt`
/// on. By that point the read that hangs has already happened. Nothing in
/// `remotefs-ftp` 1.0 takes a timeout or accepts a pre-built stream, and
/// neither does 1.2 -- checked rather than assumed. suppaftp *does* offer
/// `connect_with_stream`, but reaching it means not using `FtpFs` at all,
/// which is a different and much larger change.
///
/// So the blocking call moves to a thread and the deadline lives out here. A
/// timeout returns an error naming the host and the limit; the session is
/// lost rather than cancelled, because a blocked `read` cannot be interrupted
/// from outside.
///
/// **The abandoned thread tidies up after itself.** If the server answers
/// late, the send fails -- this end of the channel is long gone -- and the
/// client is dropped on the spot, which closes the connection. So a server
/// that is slow rather than dead costs one thread until it replies and leaks
/// nothing afterwards. Not free, and worth it: the alternative is the
/// application hanging until it is killed, which is what this replaces.
///
/// `None` keeps the old behaviour of waiting for ever, which is what
/// `timeout_secs = 0` asks for.
fn connect_within(
    mut client: FtpFs,
    target: &Target,
    timeout: Option<Duration>,
) -> Result<FtpFs, VfsError> {
    let Some(timeout) = timeout.map(|t| t * OPEN_TIMEOUT_FACTOR) else {
        connect(&mut client, target)?;
        return Ok(client);
    };

    let (tx, rx) = mpsc::channel();
    let attempt = target.clone();
    std::thread::spawn(move || {
        let outcome = connect(&mut client, &attempt);
        // `Err` here means the deadline passed and nobody is listening. The
        // client goes out of scope with the sent value, closing the socket.
        let _ = tx.send(outcome.map(|()| client));
    });

    match rx.recv_timeout(timeout) {
        Ok(result) => result,
        // Both arms are the same failure from this side: no session arrived.
        // `Disconnected` means the thread died -- a panic in the client --
        // and saying "timed out" about it would be a lie, but there is
        // nothing more specific to report than that it did not connect.
        Err(mpsc::RecvTimeoutError::Timeout) => Err(VfsError::Io {
            context: format!("connecting to {}", target.host_port()),
            source: std::io::Error::new(
                std::io::ErrorKind::TimedOut,
                format!(
                    "the server accepted the connection and then said nothing for {}s \
                     (connection.timeout_secs x {OPEN_TIMEOUT_FACTOR})",
                    timeout.as_secs()
                ),
            ),
        }),
        Err(mpsc::RecvTimeoutError::Disconnected) => Err(VfsError::Protocol {
            context: format!("connecting to {}", target.host_port()),
            message: "the connection attempt ended without a result".into(),
        }),
    }
}

/// Open the session.
///
/// Split out so the error carries the host, which `remotefs`'s own message
/// does not. The context string is built here rather than being the bare word
/// "connecting" because every failure mode goes through it -- a refused
/// connection, a rejected certificate, a server that hung up -- and knowing
/// *which host* is the first thing you want in all of them.
fn connect(client: &mut FtpFs, target: &Target) -> Result<(), VfsError> {
    let context = format!("connecting to {}", target.host_port());

    client
        .connect()
        .map(|_| ())
        .map_err(|e| match remote::translate(e, &context) {
            // The only variant with no room for a reason of its own.
            VfsError::NotConnected => VfsError::Protocol {
                context,
                message: "the server refused the connection".into(),
            },
            other => other,
        })
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The line that cost a real server every one of its dotfiles.
    ///
    /// `..` on the reporting user's host is sticky, so its `MLSD` line
    /// carries `UNIX.mode=01755` -- five digits, which suppaftp rejects. The
    /// entry was being parsed and *then* discarded for being `..`, so a line
    /// headed for the bin took the whole listing down with it, back to
    /// `LIST`, which hides dotfiles. The name has to be read first.
    #[test]
    fn a_sticky_parent_entry_is_skipped_before_it_can_fail_to_parse() {
        let line = "modify=20261022212106;perm=fle;type=pdir;unique=FD11U4DE0D36;UNIX.group=2481;\
                    UNIX.groupname=deltagear;UNIX.mode=01755;UNIX.owner=0;UNIX.ownername=iamroot; ..";

        assert_eq!(mlsd_name(line), "..");
        assert!(
            ListParser::parse_mlsd(line).is_err(),
            "this is the line suppaftp cannot read; if that changes, the skip is still right \
             but this test is no longer pinning what it was written for"
        );
    }

    /// And a *real* entry with such a mode keeps its place in the listing.
    ///
    /// Group-writable directories on shared hosting are setgid as a matter of
    /// course, so without this one `uploads/` would send the whole directory
    /// back to `LIST` and hide every dotfile beside it.
    #[test]
    fn a_setgid_directory_survives_without_its_mode() {
        let line = "modify=20261022212106;perm=fle;type=dir;unique=X;UNIX.mode=02775;\
                    UNIX.owner=0; uploads";

        let entry = parse_mlsd_line(line).expect("the entry has to survive its own mode");
        assert_eq!(entry.name(), "uploads");
        assert!(entry.is_directory());
    }

    #[test]
    fn an_ordinary_line_is_parsed_whole() {
        let line = "modify=20260409120049;perm=adfrw;size=4580;type=file;unique=Y;\
                    UNIX.mode=0664;UNIX.owner=2481; .htaccess";

        let entry = parse_mlsd_line(line).expect("parse");
        assert_eq!(entry.name(), ".htaccess");
        assert_eq!(entry.size(), 4580);
        assert!(!entry.is_directory());
    }

    /// Only the named fact goes; everything the entry is built from stays.
    #[test]
    fn stripping_a_fact_leaves_the_rest_of_the_line() {
        let line = "modify=20261022212106;size=12;type=file;UNIX.mode=02775; notes.txt";
        let stripped = strip_fact(line, "unix.mode");

        assert!(!stripped.contains("mode"), "{stripped}");
        assert!(stripped.contains("modify=20261022212106"), "{stripped}");
        assert!(stripped.contains("size=12"), "{stripped}");
        assert!(stripped.ends_with(" notes.txt"), "{stripped}");
    }

    #[test]
    fn a_name_containing_the_separator_survives_being_read() {
        assert_eq!(
            mlsd_name("type=file;size=1; odd; name.txt"),
            "odd; name.txt"
        );
    }

    #[test]
    fn a_non_ftp_protocol_is_refused() {
        let target = Target::new(Protocol::Sftp, "box");
        assert!(matches!(
            open(&target, None, None),
            Err(VfsError::Unsupported(_))
        ));
    }

    /// The control channel must not be held to the data channel's deadline.
    ///
    /// A `226` arriving late is a slow server finishing an upload, not a dead
    /// socket, and failing it would report a transfer that worked as one that
    /// did not. The factor is what keeps the two apart, so it is pinned.
    #[test]
    fn the_control_channel_waits_longer_than_the_data_channel() {
        let data = Duration::from_secs(30);
        let control = data * CONTROL_TIMEOUT_FACTOR;

        assert!(control > data, "a late completion reply is not a hang");
        assert_eq!(control, Duration::from_secs(120));
    }

    /// The honest admission, pinned: if this ever flips to `true` without the
    /// protocol gaining a reliable `MFMT`, every FTP sync would re-copy its
    /// whole tree and the window would stop saying why.
    #[test]
    fn ftp_does_not_claim_it_can_set_timestamps() {
        for protocol in [Protocol::Ftp, Protocol::Ftps] {
            let caps = protocol.capabilities();
            assert!(caps.mtime, "MDTM gives a modification time");
            assert!(
                !caps.set_mtime,
                "MFMT is not in the base protocol and many servers lack it"
            );
            assert!(!caps.mode, "FTP has no Unix mode bits");
        }
    }

    /// FTPS must default to 21, not 990.
    ///
    /// `secure()` performs *explicit* FTPS -- a plaintext connect followed by
    /// `AUTH TLS`. 990 is the implicit-FTPS port, where the server expects a
    /// TLS handshake immediately, so defaulting to it would have `ftps://host`
    /// open a plaintext connection to a port that will never answer in
    /// plaintext.
    #[test]
    fn ftps_defaults_to_the_explicit_tls_port() {
        assert_eq!(Protocol::Ftps.default_port(), 21);
        assert_eq!(Protocol::Ftp.default_port(), 21);
    }
}
