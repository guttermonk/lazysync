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
//! a date that loses the clock on anything older than six months. `LIST`
//! remains the fallback, so a server without it behaves as it always did.
//! [`list_mlsd`] and [`stat_mlst`] have the detail, including why both had to
//! change together.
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

use std::path::{Path, PathBuf};

use remotefs::{
    fs::{FileType, Metadata, UnixPex},
    File, RemoteFs,
};
use remotefs_ftp::FtpFs;
use suppaftp::list::{File as ListedFile, ListParser, PosixPexQuery};

use super::{
    remote::{self, RemoteAdapter},
    VfsError,
};
use crate::connection::{Protocol, Secret, Target};

/// Connect to an FTP or FTPS server.
pub fn open(target: &Target, secret: Option<&Secret>) -> Result<RemoteAdapter, VfsError> {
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
    connect(&mut client, target)?;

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
pub(super) fn list_mlsd(client: &mut FtpFs, path: &Path) -> Option<Vec<File>> {
    let remote = path.to_str()?;
    let lines = client.stream()?.mlsd(Some(remote)).ok()?;

    let mut files = Vec::with_capacity(lines.len());
    for line in lines {
        let entry = ListParser::parse_mlsd(&line).ok()?;

        // `.` and `..` are facts about the directory, not things in it.
        // `MLSD` names them as `cdir` and `pdir` types, but servers vary, so
        // the name is what gets checked.
        if matches!(entry.name(), "." | "..") {
            continue;
        }

        files.push(convert_listed(path.join(entry.name()), &entry));
    }

    Some(files)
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
pub(super) fn stat_mlst(client: &mut FtpFs, path: &Path) -> Option<File> {
    let remote = path.to_str()?;
    let line = client.stream()?.mlst(Some(remote)).ok()?;
    let entry = ListParser::parse_mlst(&line).ok()?;

    // `MLST` echoes the path it was asked about, which servers render in
    // their own way -- absolute, relative, sometimes normalised. The caller
    // knows which path it asked for, so that is the one that comes back.
    Some(convert_listed(path.to_path_buf(), &entry))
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

    #[test]
    fn a_non_ftp_protocol_is_refused() {
        let target = Target::new(Protocol::Sftp, "box");
        assert!(matches!(open(&target, None), Err(VfsError::Unsupported(_))));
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
