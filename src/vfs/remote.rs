//! One [`Vfs`] implementation for every `remotefs` backend.
//!
//! This exists because `remotefs-ssh`, `-ftp`, `-webdav`, `-aws-s3` and
//! `-smb` all implement the same `RemoteFs` trait. Everything lazysync needs
//! on top of that -- translating entries and errors, streaming reads and
//! writes, resolving a starting directory -- is identical across them, so
//! writing it per protocol would be four copies of the same code drifting
//! apart.
//!
//! What stays protocol-specific is only what genuinely differs:
//!
//! - **Construction.** Each crate takes its own options type, and SSH needs a
//!   host key check before it connects at all.
//! - **Capabilities.** The planner's comparison rules turn on these, and
//!   getting one wrong is how a sync re-copies an unchanged tree. They are
//!   declared per protocol in [`Protocol::capabilities`] rather than guessed
//!   from the `remotefs` flags, because `remotefs` describes streams and
//!   seeking while the planner asks about timestamps and their precision.
//!
//! So each backend module reduces to "build the client, hand it here".

use std::{
    io::{Read, Write},
    path::{Path, PathBuf},
};

use remotefs::{
    fs::{File, FileType, ReadOptions, SetMetadata, UnixPex, WriteOptions},
    RemoteError, RemoteErrorType, RemoteFs,
};
use remotefs_ftp::FtpFs;

use super::{
    Capabilities, Entry, EntryKind, Naming, ReadHandle, Vfs, VfsError, WriteHandle, WriteMetadata,
};
use crate::connection::{Protocol, Target};

/// A connected remote filesystem.
pub struct RemoteAdapter {
    client: Client,
    protocol: Protocol,
    target: Target,
    /// Where `GoHome` goes, and the default starting directory.
    home: Option<PathBuf>,

    /// Directories this session has seen exist, so the walk in
    /// [`Vfs::create_dir`] does not re-ask about the same ancestors.
    ///
    /// That walk goes top-down -- it has to, or it stats paths whose parent
    /// may be missing, which over FTP kills the session -- and a plan
    /// creating two hundred directories under one root would otherwise ask
    /// about that root two hundred times. Only confirmations go in: a path
    /// seen as a directory, or one just created.
    ///
    /// Session-lifetime and best effort. Something removing a directory
    /// underneath lazysync is a race the next listing shows honestly, and the
    /// cost of being wrong here is a `MKD` skipped, not a file lost.
    known_dirs: std::collections::HashSet<PathBuf>,
}

/// The connected client.
///
/// An enum rather than one `dyn RemoteFs`, for a single reason: listing a
/// directory with `MLSD` needs the concrete `FtpFs`, and `MLSD` is what makes
/// dotfiles appear over FTP at all. Everything else in here goes through the
/// trait, so the split costs one `as_remote()` and nothing else.
enum Client {
    /// SFTP and SCP, which need nothing the trait does not offer.
    Remote(Box<dyn RemoteFs + Send>),
    /// FTP and FTPS, with whether the server offered `MLSD`.
    Ftp { client: Box<FtpFs>, mlsd: bool },
}

impl Client {
    fn as_remote(&mut self) -> &mut (dyn RemoteFs + Send) {
        match self {
            Self::Remote(client) => client.as_mut(),
            Self::Ftp { client, .. } => client.as_mut(),
        }
    }

    /// For the one question that can be asked without a round trip.
    fn as_remote_ref(&self) -> &(dyn RemoteFs + Send) {
        match self {
            Self::Remote(client) => client.as_ref(),
            Self::Ftp { client, .. } => client.as_ref(),
        }
    }
}

impl RemoteAdapter {
    /// Wrap a connected client.
    ///
    /// `home` is resolved by the caller, because how you find it is the one
    /// remaining protocol difference: SSH runs `pwd`, FTP asks for the working
    /// directory, and S3 has no such concept.
    pub fn new(
        client: Box<dyn RemoteFs + Send>,
        protocol: Protocol,
        target: Target,
        home: Option<PathBuf>,
    ) -> Self {
        Self {
            client: Client::Remote(client),
            protocol,
            target,
            home,
            known_dirs: std::collections::HashSet::new(),
        }
    }

    /// Wrap a connected FTP client, keeping it concrete.
    ///
    /// `mlsd` is what the server said when asked, not what it will be asked:
    /// a listing cannot stop to run `FEAT`, and the answer does not change
    /// within a session.
    pub fn ftp(client: FtpFs, mlsd: bool, target: Target, home: Option<PathBuf>) -> Self {
        Self {
            client: Client::Ftp {
                client: Box::new(client),
                mlsd,
            },
            protocol: target.protocol,
            target,
            home,
            known_dirs: std::collections::HashSet::new(),
        }
    }

    pub const fn target(&self) -> &Target {
        &self.target
    }

    pub const fn protocol(&self) -> Protocol {
        self.protocol
    }

    pub fn is_connected(&self) -> bool {
        self.client.as_remote_ref().is_connected()
    }

    pub fn disconnect(&mut self) {
        if let Err(e) = self.client.as_remote().disconnect() {
            // Worth a log line and nothing more: the session is being thrown
            // away regardless.
            tracing::debug!("disconnect from {}: {e}", self.target.display());
        }
    }

    /// Ask the server for its idea of the current directory, **by running
    /// `pwd` as a shell command**.
    ///
    /// SSH only. `RemoteFs` has no `pwd` of its own, so this goes out over an
    /// exec channel -- which means it works exactly where a shell does.
    /// `None` where the server declines: an SFTP-only account with no shell
    /// cannot answer, which is common and not an error.
    ///
    /// A protocol with a working directory of its own must not use this. FTP
    /// has `PWD`, and sending it the string `pwd` over a non-existent exec
    /// channel just fails -- see `ftp::open`, which reads it off the live
    /// client before it is boxed up in here.
    pub fn probe_home_via_shell_pwd(&mut self) -> Option<PathBuf> {
        let output = self.client.as_remote().exec("pwd").ok()?;
        let path = output.stdout.trim();
        if path.starts_with('/') {
            Some(PathBuf::from(path))
        } else {
            tracing::debug!("`pwd` on {} gave {path:?}", self.target.display());
            None
        }
    }

    pub fn set_home(&mut self, home: Option<PathBuf>) {
        self.home = home;
    }

    /// Open the session.
    ///
    /// Separate from [`RemoteAdapter::new`] so a backend module can wrap the
    /// error with its own context -- `remotefs`'s message for a refused FTP
    /// connection is just "connection error", which tells the user nothing
    /// about which host.
    pub fn connect_now(&mut self) -> Result<(), VfsError> {
        self.client
            .as_remote()
            .connect()
            .map(|_| ())
            .map_err(|e| translate(e, "connecting"))
    }

    /// Stat one path, asking the question the server will answer honestly.
    ///
    /// **The one place a stat is taken**, because the two ways of asking do
    /// not see the same filesystem. `remotefs-ftp` implements `stat` by
    /// listing the *parent* and finding the entry in it, and that listing is
    /// a plain `LIST` -- which is `ls`, which hides dotfiles. So a `.zed`
    /// that `MLSD` had just drawn on screen did not exist as far as a stat
    /// was concerned, and every decision made from one was wrong about it:
    /// `is_dir` said "not a directory", so deleting it tried `DELE` on a
    /// directory and reported `/private/.zed does not exist` about a path in
    /// plain sight.
    ///
    /// `MLST` asks about the path itself and answers for a dotfile like
    /// anything else. It is also what keeps the stat and the listing agreeing
    /// about timestamps, which is the other reason it exists -- see
    /// [`super::ftp::stat_mlst`].
    fn stat_file(&mut self, path: &Path, context: &str) -> Result<File, VfsError> {
        // Both FTP branches, because both ways of hiding a dotfile have to be
        // answered: `MLST` where the server has it, and a parent listing with
        // `LIST -a` where it does not. The second is the same walk
        // `remotefs` would do, with the one flag that makes it tell the
        // truth.
        let asked = match &mut self.client {
            Client::Ftp { client, mlsd: true } => super::ftp::stat_mlst(client, path),
            Client::Ftp {
                client,
                mlsd: false,
            } => super::ftp::stat_via_list_all(client, path).map(Ok),
            Client::Remote(_) => None,
        };

        // **A definite answer either way ends it here.** `Some(Err(..))` means
        // the server said the path is not there, and falling through to ask
        // again would not change that -- it would cost a round trip, and over
        // FTP it costs the session: `remotefs-ftp` stats by listing the
        // parent, and a `LIST` of a directory that does not exist comes back
        // refused at completion, which it treats as a control channel out of
        // sync and answers by marking the connection unusable. Every call
        // after that fails, whatever it is about.
        //
        // That is the whole of a mirror that could not run: the first thing
        // it does is check for its backup directory, which on the first
        // mirror has never existed, and asking the second way killed the
        // connection before a single file moved.
        match asked {
            Some(answer) => answer,
            None => self
                .client
                .as_remote()
                .stat(path)
                .map_err(|e| translate(e, context)),
        }
    }
}

impl Vfs for RemoteAdapter {
    fn scheme(&self) -> &str {
        self.protocol.scheme()
    }

    fn naming(&self) -> Naming {
        // Host plus path, so two panes showing `/srv/www` cannot be confused
        // for each other.
        Naming::Host(self.target.host.clone())
    }

    fn capabilities(&self) -> Capabilities {
        self.protocol.capabilities()
    }

    fn has_session(&self) -> bool {
        true
    }

    fn keepalive(&mut self, path: &Path) -> Result<(), VfsError> {
        // `stat` rather than a protocol NOOP: `remotefs` exposes no NOOP, and
        // a stat is one round trip on a path the server already has open --
        // which is also a better liveness test, since it proves the session
        // can still *do* something rather than merely that a socket is open.
        //
        // A path that has gone missing is not a dead connection: somebody
        // deleted a directory on the server, which the next reload will show
        // honestly. Only the connection errors propagate.
        match self.stat_file(path, &format!("checking {}", path.display())) {
            Ok(_) => Ok(()),
            Err(e) if e.is_not_found() => Ok(()),
            Err(e) => Err(e),
        }
    }

    fn list(&mut self, path: &Path) -> Result<Vec<Entry>, VfsError> {
        // Dotfiles have to be asked for over FTP, because `LIST` is answered
        // with `ls` and `ls` hides them. `MLSD` where the server has it,
        // `LIST -a` where it does not, and plain `LIST` when neither answers
        // -- which lists what it always did rather than failing.
        if let Client::Ftp { client, mlsd } = &mut self.client {
            if *mlsd {
                // `Some(Err(..))` is the server answering *about this path* --
                // not there, or not yours to read -- and that ends the
                // question. Falling through to the plain `LIST` below would
                // send a second command at a path already refused, and its
                // refusal arrives after the data connection has been
                // accepted: `remotefs-ftp` reads that as a control channel
                // out of step and marks the session unusable, so every call
                // after it fails too. One unreadable directory would take the
                // whole walk with it, reported as "the connection dropped".
                match super::ftp::list_mlsd(client, path) {
                    Some(Ok(files)) => return Ok(files.iter().map(convert).collect()),
                    Some(Err(e)) => return Err(e),
                    None => {}
                }
            } else if let Some(files) = super::ftp::list_all(client, path) {
                return Ok(files.iter().map(convert).collect());
            }
        }

        let files = self
            .client
            .as_remote()
            .list_dir(path)
            .map_err(|e| translate(e, &format!("listing {}", path.display())))?;

        Ok(files.iter().map(convert).collect())
    }

    fn is_dir(&mut self, path: &Path) -> bool {
        // `stat` rather than `exists`: synchronized browsing needs to know it
        // is a *directory*, because following the other pane into a path that
        // happens to be a file would show an empty listing with no
        // explanation.
        match self.stat_file(path, "is_dir") {
            Ok(file) => matches!(file.metadata.file_type, FileType::Directory),
            Err(_) => false,
        }
    }

    fn create_dir(&mut self, path: &Path) -> Result<(), VfsError> {
        // 0o755, matching `mkdir` with a standard umask. The server applies
        // its own on top.
        let mode = UnixPex::from(0o755);

        // remotefs creates one level only, so the missing ancestors are ours
        // to find -- and **the order they are asked about is the whole
        // problem.**
        //
        // Asking from the deepest path upwards means the first question is
        // about a path whose parent may not exist, and over FTP that question
        // is fatal: `remotefs-ftp` answers a stat by listing the *parent*,
        // and a `LIST` of a directory that is not there is accepted by the
        // server and refused at completion, which it reads as a control
        // channel out of sync. It then marks the whole session unusable and
        // every later call fails, whatever it is about. A mirror's first act
        // is to check for its backup directory, which on the first mirror has
        // never existed -- so the first thing it ever did was kill its own
        // connection.
        //
        // Downwards, every stat is of a path whose parent exists, because the
        // walk has just confirmed it. The root is the base case: it is there
        // by definition, and `MKD /` is a request no server should be sent.
        //
        // The cost is a round trip per component rather than per *missing*
        // component, paid only when creating a directory. The saving was a
        // round trip or two; the price was the session.
        let mut here = PathBuf::from("/");
        let mut creating = false;

        for part in path.components().skip(1) {
            here.push(part.as_os_str());

            // Once something has been created, everything below it is new
            // too -- no point asking about a directory this loop made a
            // moment ago. Nor about one an earlier call already confirmed:
            // a plan creating two hundred directories under one root would
            // otherwise ask about that root two hundred times.
            if !creating && self.known_dirs.contains(&here) {
                continue;
            }

            if !creating {
                match self.stat_file(&here, &format!("checking {}", here.display())) {
                    Ok(file) if matches!(file.metadata.file_type, FileType::Directory) => {
                        self.known_dirs.insert(here.clone());
                        continue;
                    }
                    // Something is there and it is not a directory. Creating
                    // under it cannot work, and the server's own refusal is a
                    // better message than one invented here.
                    Ok(_) => {}
                    Err(e) if e.is_not_found() => creating = true,
                    Err(e) => return Err(e),
                }
            }

            match self.client.as_remote().create_dir(&here, Some(mode)) {
                Ok(()) => {}
                // Not an error: two panes following each other can both ask
                // for the same path, and a race between them is harmless.
                Err(e) if matches!(e.kind(), RemoteErrorType::AlreadyExists) => {}
                Err(e) => return Err(translate(e, &format!("creating {}", here.display()))),
            }

            // Either way it is there now.
            self.known_dirs.insert(here.clone());
        }

        Ok(())
    }

    fn stat(&mut self, path: &Path) -> Result<Entry, VfsError> {
        let file = self.stat_file(path, &format!("stat {}", path.display()))?;
        Ok(convert(&file))
    }

    fn open_read(&mut self, path: &Path, offset: u64) -> Result<Box<dyn ReadHandle>, VfsError> {
        let mut opts = ReadOptions::default();
        if offset > 0 {
            opts = opts.offset(offset);
        }
        let stream = self
            .client
            .as_remote()
            .open(path, &opts)
            .map_err(|e| translate(e, &format!("opening {}", path.display())))?;
        Ok(Box::new(RemoteRead {
            stream: Some(stream),
            path: path.to_path_buf(),
        }))
    }

    fn open_write(
        &mut self,
        path: &Path,
        metadata: &WriteMetadata,
        append: bool,
    ) -> Result<Box<dyn WriteHandle>, VfsError> {
        // The size hint is not a nicety: SCP sends a length before the data,
        // so a wrong one corrupts the transfer rather than merely slowing it.
        let mut opts = WriteOptions::default().size_hint(metadata.size);

        // Applied during the write where the protocol allows it: one round
        // trip instead of two, and no window where the file exists with the
        // wrong timestamp.
        if let Some(mtime) = metadata.mtime {
            opts = opts.modified(mtime.into());
        }
        if let Some(mode) = metadata.mode {
            opts = opts.mode(UnixPex::from(mode & 0o7777));
        }

        let stream = if append {
            self.client.as_remote().append(path, &opts)
        } else {
            self.client.as_remote().create(path, &opts)
        }
        .map_err(|e| translate(e, &format!("opening {} for writing", path.display())))?;

        Ok(Box::new(RemoteWrite {
            stream: Some(stream),
            path: path.to_path_buf(),
        }))
    }

    fn read_into(&mut self, path: &Path, dest: &mut (dyn Write + Send)) -> Result<u64, VfsError> {
        self.client
            .as_remote()
            .read_file(path, &ReadOptions::default(), dest)
            .map_err(|e| translate(e, &format!("reading {}", path.display())))
    }

    fn write_from(
        &mut self,
        path: &Path,
        metadata: &WriteMetadata,
        src: &mut (dyn Read + Send),
    ) -> Result<u64, VfsError> {
        let mut opts = WriteOptions::default().size_hint(metadata.size);
        if let Some(mtime) = metadata.mtime {
            opts = opts.modified(mtime.into());
        }
        if let Some(mode) = metadata.mode {
            opts = opts.mode(UnixPex::from(mode & 0o7777));
        }

        self.client
            .as_remote()
            .write_file(path, &opts, src)
            .map_err(|e| translate(e, &format!("writing {}", path.display())))
    }

    fn set_times(&mut self, path: &Path, metadata: &WriteMetadata) -> Result<(), VfsError> {
        if !self.capabilities().set_mtime {
            return Err(VfsError::Unsupported(format!(
                "{} cannot set timestamps",
                self.protocol
            )));
        }

        let mut set = SetMetadata::default();
        if let Some(mtime) = metadata.mtime {
            set = set.modified(mtime.into());
        }
        if let Some(mode) = metadata.mode {
            set = set.mode(UnixPex::from(mode & 0o7777));
        }

        self.client
            .as_remote()
            .set_metadata(path, &set)
            .map_err(|e| translate(e, &format!("setting metadata on {}", path.display())))
    }

    fn set_mode(&mut self, path: &Path, mode: u32) -> Result<(), VfsError> {
        // Gated on `mode`, not `set_mtime`: FTP has no permission bits to
        // speak of, and saying so beats a protocol error from the server.
        if !self.capabilities().mode {
            return Err(VfsError::Unsupported(format!(
                "{} has no permission bits",
                self.protocol
            )));
        }

        let set = SetMetadata::default().mode(UnixPex::from(mode & 0o7777));
        self.client
            .as_remote()
            .set_metadata(path, &set)
            .map_err(|e| translate(e, &format!("setting the mode on {}", path.display())))
    }

    fn remove_file(&mut self, path: &Path) -> Result<(), VfsError> {
        self.client
            .as_remote()
            .remove_file(path)
            .map_err(|e| translate(e, &format!("removing {}", path.display())))
    }

    /// Delete a directory and everything in it, walked here rather than by
    /// `remotefs`.
    ///
    /// Its recursion is built on `stat` and `list_dir`, and over FTP both of
    /// those are `LIST`, which is `ls`, which hides dotfiles. That made this
    /// wrong twice over. Asked to delete `.zed` it failed at the first step,
    /// reporting that a directory in plain sight did not exist. Asked to
    /// delete a directory *containing* a dotfile it would have got further
    /// and done worse: removed every child the server was willing to admit
    /// to, then failed on a `RMD` the server still considered non-empty,
    /// leaving a half-emptied directory behind and an error that named the
    /// wrong problem.
    ///
    /// [`Vfs::list`] and [`Vfs::stat`] already ask the questions that see
    /// dotfiles -- `MLSD` and `MLST` -- so the walk is done against those.
    fn remove_dir_all(&mut self, path: &Path) -> Result<(), VfsError> {
        for entry in self.list(path)? {
            let child = path.join(&entry.name);

            // A symlink is removed as an entry and never followed, however it
            // resolves: what it points at may be outside the tree being
            // deleted, and this is a delete, so being wrong about that is not
            // recoverable.
            if matches!(entry.kind, EntryKind::Dir) {
                self.remove_dir_all(&child)?;
            } else {
                self.remove_file(&child)?;
            }
        }

        self.client
            .as_remote()
            .remove_dir(path)
            .map_err(|e| translate(e, &format!("removing {}", path.display())))
    }

    fn rename(&mut self, from: &Path, to: &Path) -> Result<(), VfsError> {
        self.client.as_remote().rename(from, to).map_err(|e| {
            translate(
                e,
                &format!("renaming {} to {}", from.display(), to.display()),
            )
        })
    }

    fn external_spec(&self, path: &Path) -> Option<crate::sync::external::Spec> {
        use crate::connection::AuthMethod;

        // SSH only. Neither rsync nor rclone can be handed an FTP location in
        // a form that reuses what lazysync already knows about it, and
        // guessing would point a tool somewhere other than the pane on screen.
        if !self.protocol.is_ssh() {
            return None;
        }

        Some(crate::sync::external::Spec::Ssh {
            user: self.target.username.clone(),
            host: self.target.host.clone(),
            port: self.target.port_or_default(),
            identity: self.target.identity_file.clone(),
            // A typed password cannot be handed on: rsync would open its own
            // session and prompt for it again, over a screen the TUI owns.
            password_auth: matches!(self.target.auth, AuthMethod::Password),
            path: path.to_path_buf(),
        })
    }

    fn home(&mut self) -> Option<PathBuf> {
        self.home.clone()
    }

    fn root(&self) -> PathBuf {
        PathBuf::from("/")
    }
}

impl Drop for RemoteAdapter {
    fn drop(&mut self) {
        self.disconnect();
    }
}

/// A remote file open for reading.
///
/// The stream is in an `Option` because `finish` consumes it and the trait
/// method takes a boxed `self`; there is nowhere else to move it out of.
struct RemoteRead {
    stream: Option<remotefs::fs::ReadStream>,
    path: PathBuf,
}

impl Read for RemoteRead {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        match &mut self.stream {
            Some(stream) => stream.read(buf),
            None => Ok(0),
        }
    }
}

impl ReadHandle for RemoteRead {
    fn finish(mut self: Box<Self>) -> Result<(), VfsError> {
        match self.stream.take() {
            Some(stream) => stream
                .finish()
                .map_err(|e| translate(e, &format!("closing the read of {}", self.path.display()))),
            None => Ok(()),
        }
    }
}

/// A remote file open for writing.
struct RemoteWrite {
    stream: Option<remotefs::fs::WriteStream>,
    path: PathBuf,
}

impl Write for RemoteWrite {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        match &mut self.stream {
            Some(stream) => stream.write(buf),
            None => Err(std::io::Error::other("the stream was already finished")),
        }
    }

    fn flush(&mut self) -> std::io::Result<()> {
        match &mut self.stream {
            Some(stream) => stream.flush(),
            None => Ok(()),
        }
    }
}

impl WriteHandle for RemoteWrite {
    fn finish(mut self: Box<Self>) -> Result<(), VfsError> {
        let Some(mut stream) = self.stream.take() else {
            return Ok(());
        };

        // Flush before finishing: `finish` closes the channel, and buffered
        // bytes that never reached the server would leave a short file the
        // caller then renames into place.
        stream.flush().map_err(|e| VfsError::Io {
            context: format!("flushing {}", self.path.display()),
            source: e,
        })?;

        stream
            .finish()
            .map_err(|e| translate(e, &format!("closing {}", self.path.display())))
    }
}

impl Drop for RemoteWrite {
    fn drop(&mut self) {
        if self.stream.is_some() {
            // A dropped write stream is a bug: the caller is about to rename a
            // file whose last bytes may never have been sent.
            tracing::warn!(
                "{} was dropped without being finished; it may be incomplete",
                self.path.display()
            );
        }
    }
}

/// Turn a `remotefs` entry into ours.
pub fn convert(file: &File) -> Entry {
    let metadata = &file.metadata;
    let kind = match metadata.file_type {
        FileType::Directory => EntryKind::Dir,
        FileType::Symlink => EntryKind::Symlink,
        // `FileType` is non-exhaustive, so a future variant has to land
        // somewhere. `File` is the safe default: browsable and not enterable,
        // which is how an unrecognised entry should behave.
        FileType::File | _ => EntryKind::File,
    };

    Entry {
        name: file.path.file_name().map_or_else(
            || file.path.display().to_string(),
            |n| n.to_string_lossy().into_owned(),
        ),
        kind,
        size: if matches!(kind, EntryKind::Dir) {
            0
        } else {
            metadata.size.unwrap_or(0)
        },
        mtime: metadata.modified.map(Into::into),
        mode: metadata.mode.map(u32::from),
        symlink_target: metadata.symlink.clone(),
        // A listing gives the link target but not what it resolves to, and
        // stat'ing every link would cost a round trip per entry -- slow enough
        // to feel on a directory of a few hundred. Entering a link falls back
        // to `is_dir`.
        symlink_to_dir: false,
    }
}

/// A refusal that means "there is nothing there", whatever code it used.
///
/// Walks the error's source chain for the `FtpError` underneath, the way
/// `remotefs-ftp` does internally, and reads the reply. The match needs both
/// halves:
///
/// - **the status**, one of the two file-unavailable codes (450, 550) --
///   anything else is not about a path existing;
/// - **the text**, which has to actually say the path is not there. 550 is
///   also what a server answers for "permission denied", and reporting that
///   as a missing file would have the caller cheerfully try to create it.
///
/// Returns `None` for everything else, so the ordinary mapping runs.
fn missing_from_reply(error: &RemoteError, context: &str) -> Option<VfsError> {
    use std::error::Error as _;

    let mut source: Option<&(dyn std::error::Error + 'static)> = error.source();
    while let Some(next) = source {
        if let Some(ftp) = next.downcast_ref::<suppaftp::FtpError>() {
            return reply_says_missing(ftp).then(|| VfsError::NotFound(context.to_owned()));
        }
        source = next.source();
    }

    None
}

/// Whether a server reply says the path is not there.
///
/// Both halves have to match. The **status** is one of the two
/// file-unavailable codes -- 550, which the specification suggests, and 450,
/// which plenty of servers use instead and which `remotefs-ftp` does not
/// recognise at all. The **text** has to actually say the path is missing:
/// 550 is equally how a server refuses one it will not show you, and reading
/// that as an absence would have the caller try to create it.
///
/// Public to the module tree because `ftp::stat_mlst` asks the same question
/// of a reply it received itself, and the two must not answer it differently.
pub(super) fn reply_says_missing(error: &suppaftp::FtpError) -> bool {
    let suppaftp::FtpError::UnexpectedResponse(response) = error else {
        return false;
    };

    let unavailable = matches!(
        response.status,
        suppaftp::Status::FileUnavailable | suppaftp::Status::RequestFileActionIgnored
    );

    let body = String::from_utf8_lossy(&response.body).to_ascii_lowercase();
    unavailable && (body.contains("no such file") || body.contains("not found"))
}

/// Whether a reply is about the *path* rather than about the command.
///
/// The two file-unavailable codes, whatever they go on to say: 550 and 450
/// are how a server refuses one path. `500`/`502` -- "command not
/// understood" -- are about `MLSD` itself, and those are the ones worth
/// asking again another way.
///
/// The distinction decides whether lazysync sends a second command at a path
/// the server has already refused, and over FTP that costs the session: the
/// `LIST` fallback is a *data* command, so its refusal arrives after the data
/// connection has been accepted, and `remotefs-ftp` reads a refusal at
/// completion as a control channel out of step. It marks the whole session
/// unusable, and every call after that fails whatever it is about.
pub(super) fn reply_refuses_path(error: &suppaftp::FtpError) -> bool {
    let suppaftp::FtpError::UnexpectedResponse(response) = error else {
        return false;
    };

    matches!(
        response.status,
        suppaftp::Status::FileUnavailable | suppaftp::Status::RequestFileActionIgnored
    )
}

/// Map a `remotefs` error onto the variants the UI distinguishes.
/// The reason an authentication was refused, without saying so twice.
///
/// `RemoteError` renders as `authentication failed (Invalid response: ...)`
/// and [`VfsError::AuthFailed`] prefixes it with the same three words, so the
/// pair arrived on screen as "authentication failed: authentication failed
/// (...)" -- which buries the only part that says anything.
fn auth_reason(error: &RemoteError) -> String {
    let text = error.to_string();

    let reason = text
        .strip_prefix("authentication failed")
        .map_or(text.as_str(), |rest| {
            rest.trim_start_matches([' ', ':']).trim()
        });
    let reason = reason
        .strip_prefix('(')
        .and_then(|inner| inner.strip_suffix(')'))
        .unwrap_or(reason);

    if reason.is_empty() {
        // Nothing left to quote, so say what happened rather than nothing.
        "the server rejected the credentials".to_owned()
    } else {
        reason.to_owned()
    }
}

pub fn translate(error: RemoteError, context: &str) -> VfsError {
    // Before the kind, because the kind is wrong for this one.
    //
    // **A server that says 450 for a missing path.** `remotefs-ftp` treats
    // only 550 as "file unavailable" and probes to disambiguate it; a 450
    // falls through as a generic protocol error, and a protocol error is not
    // a not-found. So asking about a directory that simply does not exist --
    // `.lazysync-backup`, on the first mirror that ever needed one -- came
    // back as a failure rather than as "create it", and the mirror stopped
    // on its first row.
    //
    // 450 is "file action not taken; file unavailable" and is nominally
    // transient, which is why neither code alone is enough to go on. The
    // server's own words are: `450 /www/sandbox/.lazysync-backup: No such
    // file or directory`. Code *and* message, so `550 Permission denied`
    // stays the permission error it is.
    if let Some(missing) = missing_from_reply(&error, context) {
        return missing;
    }

    match error.kind() {
        // `StatFailed` joins the not-found cases on purpose: a server
        // answering a stat for a path that is not there is the usual way
        // "missing" arrives, and synchronized browsing has to read it as
        // absent-and-fine rather than as an error worth a status message.
        RemoteErrorType::NoSuchFileOrDirectory
        | RemoteErrorType::CouldNotOpenFile
        | RemoteErrorType::StatFailed => VfsError::NotFound(context.to_owned()),
        RemoteErrorType::PermissionDenied | RemoteErrorType::FileCreateDenied => {
            VfsError::PermissionDenied(context.to_owned())
        }
        // "There is no session" -- nothing further to say, and the only case
        // callers rewrite into a friendlier message.
        RemoteErrorType::NotConnected => VfsError::NotConnected,

        // `ConnectionError` is *not* collapsed into the above, because
        // `remotefs` uses it for anything that went wrong while establishing a
        // session -- including a failed TLS handshake, where the reason lives
        // in the error's source. Collapsing it threw that away and reported a
        // rejected certificate as "the server refused the connection", which
        // sends you to look at your firewall over something else entirely.
        // `tests/ftp.rs` pins this.
        // Its own variant rather than a `Protocol` error, because a caller
        // part-way through a long sequence -- a tree walk, a queue of
        // transfers -- has to be able to tell "this path failed" from "the
        // session is gone, and so is every answer after this one". The
        // message is kept either way, and the two render identically.
        RemoteErrorType::ConnectionError => VfsError::ConnectionLost {
            context: context.to_owned(),
            message: error.to_string(),
        },
        // Authentication is the one a user can act on immediately, so it keeps
        // its own variant rather than becoming a generic protocol error.
        RemoteErrorType::AuthenticationFailed => VfsError::AuthFailed(auth_reason(&error)),
        RemoteErrorType::UnsupportedFeature => VfsError::Unsupported(error.to_string()),
        _ => VfsError::Protocol {
            context: context.to_owned(),
            message: error.to_string(),
        },
    }
}

#[cfg(test)]
mod tests {
    use std::time::{Duration, SystemTime};

    use remotefs::fs::Metadata;

    use super::*;

    fn file(name: &str, file_type: FileType) -> File {
        File::new(
            PathBuf::from("/srv/www").join(name),
            Metadata::default().file_type(file_type),
        )
    }

    #[test]
    fn a_listing_entry_keeps_only_its_name() {
        let entry = convert(&file("index.html", FileType::File));
        assert_eq!(entry.name, "index.html");
        assert_eq!(entry.kind, EntryKind::File);
    }

    #[test]
    fn a_directory_reports_no_apparent_size() {
        let mut dir = file("src", FileType::Directory);
        dir.metadata.size = Some(4096);

        let entry = convert(&dir);
        assert_eq!(entry.kind, EntryKind::Dir);
        assert_eq!(
            entry.size, 0,
            "a directory's apparent size is meaningless, and 4096 would read as a real size"
        );
        assert!(entry.is_dir_like());
    }

    #[test]
    fn size_mode_and_mtime_come_through() {
        let when = SystemTime::UNIX_EPOCH + Duration::from_secs(1_700_000_000);
        let mut f = file("notes.md", FileType::File);
        f.metadata.size = Some(1234);
        f.metadata.modified = Some(when);
        f.metadata.mode = Some(UnixPex::from(0o644));

        let entry = convert(&f);
        assert_eq!(entry.size, 1234);
        assert_eq!(entry.mode, Some(0o644));
        assert_eq!(entry.mtime.unwrap().timestamp(), 1_700_000_000);
    }

    #[test]
    fn an_executable_is_detected_from_its_mode() {
        let mut f = file("deploy.sh", FileType::File);
        f.metadata.mode = Some(UnixPex::from(0o755));
        assert!(convert(&f).is_executable());

        let mut f = file("notes.md", FileType::File);
        f.metadata.mode = Some(UnixPex::from(0o644));
        assert!(!convert(&f).is_executable());
    }

    /// A server with no timestamps must produce `None`, not epoch zero: the
    /// confirmation window renders the difference, and 1970 would read as a
    /// real date.
    #[test]
    fn a_missing_timestamp_stays_missing() {
        let entry = convert(&file("x", FileType::File));
        assert_eq!(entry.mtime, None);
        assert_eq!(entry.mode, None);
    }

    #[test]
    fn a_symlink_keeps_its_target() {
        let mut f = file("current", FileType::Symlink);
        f.metadata.symlink = Some(PathBuf::from("/srv/www/releases/7"));

        let entry = convert(&f);
        assert_eq!(entry.kind, EntryKind::Symlink);
        assert_eq!(
            entry.symlink_target,
            Some(PathBuf::from("/srv/www/releases/7"))
        );
    }

    #[test]
    fn errors_map_to_actionable_variants() {
        assert!(matches!(
            translate(
                RemoteError::new(RemoteErrorType::NoSuchFileOrDirectory),
                "listing /nope"
            ),
            VfsError::NotFound(_)
        ));
        assert!(matches!(
            translate(
                RemoteError::new(RemoteErrorType::PermissionDenied),
                "listing /root"
            ),
            VfsError::PermissionDenied(_)
        ));
        assert!(matches!(
            translate(
                RemoteError::new(RemoteErrorType::AuthenticationFailed),
                "connecting"
            ),
            VfsError::AuthFailed(_)
        ));
        assert!(matches!(
            translate(RemoteError::new(RemoteErrorType::NotConnected), "listing"),
            VfsError::NotConnected
        ));
    }

    /// A connection error must keep its reason.
    ///
    /// `remotefs` reports a failed TLS handshake as `ConnectionError` with the
    /// real cause in the source. This used to collapse into the payload-free
    /// `NotConnected`, so a rejected certificate surfaced as "the server
    /// refused the connection" -- which sends you to check a firewall over
    /// something that has nothing to do with one.
    #[test]
    fn a_connection_error_keeps_its_reason() {
        let error = RemoteError::with_source(
            RemoteErrorType::ConnectionError,
            std::io::Error::other("certificate verification failed: unknown issuer"),
        );

        match translate(error, "connecting to box:21") {
            VfsError::ConnectionLost { context, message } => {
                assert_eq!(context, "connecting to box:21");
                assert!(
                    message.contains("certificate"),
                    "the cause has to survive the translation: {message}"
                );
            }
            other => panic!("expected a ConnectionLost error carrying the cause, got {other:?}"),
        }
    }

    /// Build the error `remotefs-ftp` produces from a server reply.
    fn reply(status: suppaftp::Status, body: &str) -> RemoteError {
        RemoteError::with_source(
            RemoteErrorType::ProtocolError,
            suppaftp::FtpError::UnexpectedResponse(suppaftp::types::Response {
                status,
                body: body.as_bytes().to_vec(),
            }),
        )
    }

    /// **The reply that stopped a mirror on its first row.**
    ///
    /// The server answers a path that is not there with 450 rather than 550,
    /// and `remotefs-ftp` only disambiguates 550 -- so "the backup directory
    /// does not exist yet", which is the ordinary state of the first mirror
    /// that ever needed one, arrived as a protocol error. The caller's next
    /// move was to report the row failed rather than to create the
    /// directory.
    #[test]
    fn a_450_saying_no_such_file_is_a_missing_path() {
        let error = reply(
            suppaftp::Status::RequestFileActionIgnored,
            "450 /www/sandbox/.lazysync-backup: No such file or directory",
        );

        let translated = translate(error, "checking /www/sandbox/.lazysync-backup");
        assert!(
            translated.is_not_found(),
            "a server saying the path is not there means the path is not there: {translated}"
        );
    }

    /// The same for the code the specification actually suggests, which some
    /// servers do use.
    #[test]
    fn a_550_saying_no_such_file_is_a_missing_path() {
        let error = reply(
            suppaftp::Status::FileUnavailable,
            "550 /srv/www/nope: No such file or directory",
        );

        assert!(translate(error, "checking /srv/www/nope").is_not_found());
    }

    /// **But 550 is also how a server refuses one it will not show you**, and
    /// reporting that as missing would have the caller try to create it --
    /// over a directory that is there and is not theirs.
    #[test]
    fn a_550_refusing_permission_is_not_a_missing_path() {
        let error = reply(
            suppaftp::Status::FileUnavailable,
            "550 /srv/www/private: Permission denied",
        );

        let translated = translate(error, "checking /srv/www/private");
        assert!(
            !translated.is_not_found(),
            "a refusal is not an absence: {translated}"
        );
    }

    /// And a reply about something other than a path is left alone.
    #[test]
    fn an_unrelated_refusal_keeps_its_own_meaning() {
        let error = reply(
            suppaftp::Status::NotAvailable,
            "421 Too many connections from this IP",
        );

        assert!(!translate(error, "listing /srv/www").is_not_found());
    }

    /// What a rejected login actually looked like on screen:
    ///
    ///   could not connect: authentication failed: authentication failed
    ///   (Invalid response: [530] 530 Login incorrect.)
    ///
    /// Said three times over, with the one informative clause last.
    #[test]
    fn a_refused_login_does_not_say_authentication_failed_twice() {
        let error = RemoteError::with_source(
            RemoteErrorType::AuthenticationFailed,
            std::io::Error::other("Invalid response: [530] 530 Login incorrect."),
        );

        let message = translate(error, "connecting to box:21").to_string();

        assert!(
            message.contains("530 Login incorrect"),
            "the server's own words are the useful part: {message}"
        );
        assert_eq!(
            message.matches("authentication failed").count(),
            1,
            "once is enough: {message}"
        );
    }

    #[test]
    fn a_not_found_error_is_recognised_as_such() {
        let error = translate(
            RemoteError::new(RemoteErrorType::NoSuchFileOrDirectory),
            "listing /nope",
        );
        assert!(
            error.is_not_found(),
            "synchronized browsing relies on this to ghost rather than report an error"
        );
    }
}
