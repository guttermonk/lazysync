//! `~/.ssh/config`, read here rather than by `remotefs-ssh`.
//!
//! `SshOpts::config_file` exists and is the obvious route, but remotefs-ssh
//! pins ssh2-config 0.9, which has no `Match` support and rejects the keyword
//! as an unknown field. One `Match` line -- ordinary OpenSSH, which `ssh`
//! itself reads without complaint -- therefore failed *every* SFTP and SCP
//! session with `unknown field: Match`, before any network traffic and with
//! nothing in the message naming the file at fault. Resolving the config here,
//! against 0.10, is what unpins that.
//!
//! Two rules follow from how that failure looked from the outside.
//!
//! The first is that **nothing in this module can fail a connection**. The
//! config is a convenience: it saves restating a hostname, user, port and key
//! that are already written down elsewhere. A file lazysync merely consults
//! must never be able to stop a session it was only meant to furnish, so every
//! failure here -- no file, no permission, syntax this parser does not know --
//! degrades to "the config said nothing" and is logged rather than returned.
//!
//! The second is that a `Match` criterion lazysync cannot evaluate is treated
//! as *not* matching. `Match ... exec "..."` asks for a command to be run, and
//! running a command out of a config file to decide which key to offer is not
//! something a sync tool should do quietly. Guessing the other way is worse
//! than skipping: it would apply a block whose condition is quite possibly
//! false. Skipping loses a setting; honouring would use the wrong key.

use std::{
    fs::File,
    io::{BufRead, BufReader},
    path::{Path, PathBuf},
};

use ssh2_config::{HostParams, HostQuery, ParseRule, SshConfig};

/// What `~/.ssh/config` had to say about one host.
///
/// Every field is optional and every field is a *fallback*: what the bookmark
/// states explicitly wins, because the user typed it more recently than they
/// wrote the config file.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct Resolved {
    /// `HostName` -- the name to actually dial, which is not always the name
    /// that was typed. The distinction matters beyond saving a lookup: it is
    /// the host whose key gets verified.
    pub host_name: Option<String>,
    pub port: Option<u16>,
    pub user: Option<String>,
    /// The first `IdentityFile`, with a leading `~` expanded.
    ///
    /// OpenSSH offers each in turn; the key storage this feeds takes exactly
    /// one. First is the honest approximation -- and where several are listed,
    /// the agent usually holds the rest.
    pub identity_file: Option<PathBuf>,
}

/// Read the user's `~/.ssh/config` for one host.
///
/// `user` is the username the connection will use, where one was chosen: it
/// is a `Match user` criterion, so leaving it out can select a different
/// block than the one `ssh` would.
pub fn resolve(host: &str, user: Option<&str>) -> Resolved {
    let Some(path) = dirs::home_dir().map(|home| home.join(".ssh").join("config")) else {
        return Resolved::default();
    };

    if !path.is_file() {
        return Resolved::default();
    }

    read(&path, host, user)
}

fn read(path: &Path, host: &str, user: Option<&str>) -> Resolved {
    let file = match File::open(path) {
        Ok(file) => file,
        Err(e) => {
            tracing::debug!("not reading {}: {e}", path.display());
            return Resolved::default();
        }
    };

    match resolve_from(&mut BufReader::new(file), host, user) {
        Ok(resolved) => resolved,
        Err(e) => {
            // Warn rather than fail: see the module docs. The wording says
            // what lazysync is going to do about it, because the alternative
            // -- a connection that quietly ignores the config and then fails
            // to authenticate -- is the confusing one.
            tracing::warn!(
                "could not read {}: {e}. Connecting with what the bookmark says instead.",
                path.display()
            );
            Resolved::default()
        }
    }
}

/// The parse itself, against a reader so the tests do not need the real file.
fn resolve_from(
    reader: &mut impl BufRead,
    host: &str,
    user: Option<&str>,
) -> Result<Resolved, ssh2_config::SshParserError> {
    let config = SshConfig::default()
        // `None` skips the block. The criteria that reach this hook are the
        // ones ssh2-config cannot decide for itself -- `exec` above all; see
        // the module docs for why skipping is the safe direction.
        .match_hook(|_| None)
        // Lenient on purpose. This file belongs to the user and to OpenSSH,
        // not to lazysync: a keyword this parser has never heard of is a
        // reason to ignore a line, never a reason to refuse a connection.
        // (0.10 dropped `ALLOW_UNSUPPORTED_FIELDS`; it generates its fields
        // from OpenSSH's own `readconf.c`, so there is no longer a class of
        // options it knows about but cannot parse.)
        .parse(reader, ParseRule::ALLOW_UNKNOWN_FIELDS)?;

    let mut query = HostQuery::new(host);
    if let Some(user) = user {
        query = query.user(user);
    }

    Ok(from_params(&config.query_with(&query)))
}

fn from_params(params: &HostParams) -> Resolved {
    Resolved {
        host_name: params.host_name.clone(),
        port: params.port,
        user: params.user.clone(),
        identity_file: params
            .identity_file
            .as_ref()
            .and_then(|files| files.first())
            .map(|path| expand_tilde(path)),
    }
}

/// Expand a leading `~`.
///
/// Belt and braces: a path that is already absolute passes through untouched,
/// so this costs nothing if the parser expanded it, and saves offering libssh2
/// a literal `~/.ssh/id_ed25519` if it did not.
fn expand_tilde(path: &Path) -> PathBuf {
    let Ok(rest) = path.strip_prefix("~") else {
        return path.to_path_buf();
    };

    dirs::home_dir().map_or_else(|| path.to_path_buf(), |home| home.join(rest))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn resolve_str(text: &str, host: &str) -> Resolved {
        resolve_from(&mut text.as_bytes(), host, None).expect("this config should parse")
    }

    /// The regression. A `Match` block is valid OpenSSH, and used to make
    /// every SSH connection fail with `unknown field: Match` -- including
    /// connections to hosts the block has nothing to do with.
    #[test]
    fn a_config_containing_match_still_parses() {
        let config = "\
Match host github.com exec \"yubikey-present\"
  IdentityFile ~/.ssh/id_gh

Host files
  HostName files.example.com
  User greg
";

        assert_eq!(
            resolve_str(config, "files").host_name.as_deref(),
            Some("files.example.com")
        );
    }

    /// What `ALLOW_UNKNOWN_FIELDS` alone would have got wrong under 0.9: the
    /// `Match` line was skipped but its body was not, so an `IdentityFile`
    /// meant for one host leaked into the block around it and got offered to
    /// every server. Hardware keys do not survive that quietly -- each one is
    /// a touch prompt and a spent authentication attempt.
    #[test]
    fn a_match_block_does_not_leak_into_its_surroundings() {
        let config = "\
Match host github.com exec \"yubikey-present\"
  IdentityFile ~/.ssh/id_gh

Host files
  HostName files.example.com
";

        assert_eq!(
            resolve_str(config, "files").identity_file,
            None,
            "the key belongs to the Match block, not to every host after it"
        );
        assert_eq!(
            resolve_str(config, "other").identity_file,
            None,
            "nor to the hosts before it"
        );
    }

    /// `exec` must not run. The criterion is unevaluatable here by choice, and
    /// unevaluatable means the block does not apply.
    #[test]
    fn an_exec_criterion_skips_its_block_rather_than_running_anything() {
        let config = "\
Match host files exec \"true\"
  Port 2222
";

        assert_eq!(resolve_str(config, "files").port, None);
    }

    /// Criteria the parser *can* decide are still honoured -- otherwise this
    /// would have fixed the error by ignoring `Match` entirely, which is a
    /// different way of getting it wrong.
    #[test]
    fn a_match_on_host_alone_still_applies() {
        let config = "\
Match host files
  Port 2222
  User greg
";

        let resolved = resolve_str(config, "files");
        assert_eq!(resolved.port, Some(2222));
        assert_eq!(resolved.user.as_deref(), Some("greg"));
        assert_eq!(
            resolve_str(config, "elsewhere").port,
            None,
            "the block names one host"
        );
    }

    /// An ordinary `Host` block, which is the case that has to keep working.
    #[test]
    fn a_host_block_supplies_hostname_user_port_and_key() {
        let config = "\
Host files
  HostName files.example.com
  User greg
  Port 2222
  IdentityFile /home/greg/.ssh/id_files
";

        let resolved = resolve_str(config, "files");
        assert_eq!(resolved.host_name.as_deref(), Some("files.example.com"));
        assert_eq!(resolved.user.as_deref(), Some("greg"));
        assert_eq!(resolved.port, Some(2222));
        assert_eq!(
            resolved.identity_file,
            Some(PathBuf::from("/home/greg/.ssh/id_files"))
        );
    }

    /// A keyword this parser does not know is a line to skip, not a
    /// connection to refuse. This is the whole lesson of the bug.
    #[test]
    fn an_unknown_keyword_does_not_stop_the_rest_being_read() {
        let config = "\
Host files
  NotARealSshOption yes
  Port 2222
";

        assert_eq!(resolve_str(config, "files").port, Some(2222));
    }

    #[test]
    fn a_config_with_nothing_to_say_resolves_to_nothing() {
        assert_eq!(resolve_str("", "files"), Resolved::default());
        assert_eq!(
            resolve_str("# just a comment\n", "files"),
            Resolved::default()
        );
    }

    /// A missing file is silence, not an error: most users have no config at
    /// all, and that must not look like a problem.
    #[test]
    fn a_config_that_is_not_there_resolves_to_nothing() {
        let dir = tempfile::tempdir().expect("tempdir");
        assert_eq!(
            read(&dir.path().join("config"), "files", None),
            Resolved::default()
        );
    }

    /// The degradation path, exercised through `read` so the logging and the
    /// fallback are both covered: a file lazysync cannot make sense of leaves
    /// the bookmark's own settings in charge.
    #[test]
    fn a_config_that_cannot_be_parsed_leaves_the_bookmark_in_charge() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("config");
        std::fs::write(&path, "Host files\n  Port definitely-not-a-number\n").expect("write");

        assert_eq!(read(&path, "files", None), Resolved::default());
    }

    #[test]
    fn a_leading_tilde_becomes_the_home_directory() {
        let Some(home) = dirs::home_dir() else {
            return;
        };

        assert_eq!(
            expand_tilde(Path::new("~/.ssh/id_ed25519")),
            home.join(".ssh/id_ed25519")
        );
        assert_eq!(
            expand_tilde(Path::new("/etc/ssh/key")),
            PathBuf::from("/etc/ssh/key"),
            "an absolute path is already what it should be"
        );
    }
}
