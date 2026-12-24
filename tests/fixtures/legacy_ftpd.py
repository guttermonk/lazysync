"""An FTP server from before RFC 3659, for testing the `LIST -a` fallback.

`python3 -m pyftpdlib` is a *modern* server: it offers MLSD, and its LIST
shows dotfiles because it builds the listing itself rather than running `ls`.
Both of those are the opposite of the servers the fallback exists for, so the
ordinary fixture cannot test it -- a dotfile is in its listing either way.

This one is deliberately old-fashioned in exactly two ways:

  * **No MLST or MLSD.** Removed from the command table, so they are absent
    from FEAT too and `supports_mlsd` says no.
  * **LIST hides dotfiles unless asked.** Which is what `ls` does, and the
    whole reason a `.htaccess` can be invisible in a file manager while
    sitting there in the shell.

It also keeps pyftpdlib's own reading of the option: `-a` is recognised
alone, and `-a /some/path` is read as a filename. Real servers that hand the
argument to `ls` accept the second form, so between this fixture and those
the client's two attempts are both covered.

**With `--keep-mlsd` it models a different server**: a modern one whose LIST
is still `ls`. That is the common shape in the wild -- ProFTPD, vsftpd and
Pure-FTPd all offer MLSD and all answer LIST by listing the way `ls` does --
and it is the combination that made a `.zed` visible in the pane and absent
to everything that asked about it alone, because `remotefs` implements `stat`
by listing the parent with LIST. Without a server that hides dotfiles there
*and* shows them in MLSD, a test for that bug passes either way.

Usage: legacy_ftpd.py <port> <root> <user> <pass> [--keep-mlsd]
"""

import os
import sys

from pyftpdlib.authorizers import DummyAuthorizer
from pyftpdlib.filesystems import AbstractedFS
from pyftpdlib.handlers import FTPHandler
from pyftpdlib.servers import FTPServer


class HidesDotfiles(AbstractedFS):
    """`ls` without `-a`: entries beginning with a dot are not reported.

    **Only for the `ls`-derived commands.** pyftpdlib builds LIST, NLST and
    MLSD from this one method, but a real server does not: LIST and NLST are
    `ls` and hide dotfiles, while MLSD is RFC 3659's own listing and reports
    everything. Hiding them from all three would make MLSD useless and the
    fixture would model no server that exists -- and the tests that matter
    here are exactly the ones about the two disagreeing.
    """

    LS_COMMANDS = ("LIST", "NLST")

    def listdir(self, path):
        names = super().listdir(path)

        command = getattr(self.cmd_channel, "last_cmd", "")
        if command not in self.LS_COMMANDS:
            return names
        if getattr(self.cmd_channel, "list_all", False):
            return names

        return [name for name in names if not name.startswith(".")]


class LsListingHandler(FTPHandler):
    """LIST hides dotfiles. Whether MLSD exists is decided per server."""

    abstracted_fs = HidesDotfiles

    def pre_process_command(self, line, cmd, arg):
        # Here rather than in `process_command`, which is a layer too late:
        # pyftpdlib resolves `LIST -a` to the working directory's path before
        # dispatching, so by then the option it is being asked about is gone.
        #
        # Set on every LIST, so one `-a` cannot leave the next plain listing
        # showing dotfiles.
        self.last_cmd = cmd
        if cmd == "LIST":
            self.list_all = arg.strip().lower() in ("-a", "-al", "-la")
        super().pre_process_command(line, cmd, arg)


def main():
    if len(sys.argv) not in (5, 6):
        print(__doc__.strip().splitlines()[-1], file=sys.stderr)
        return 64

    port, root, user, password = sys.argv[1], sys.argv[2], sys.argv[3], sys.argv[4]
    keep_mlsd = len(sys.argv) == 6 and sys.argv[5] == "--keep-mlsd"

    authorizer = DummyAuthorizer()
    authorizer.add_user(user, password, os.path.abspath(root), perm="elradfmwMT")

    class Handler(LsListingHandler):
        # The command table is a class attribute, so a copy without the two
        # commands is a server that never knew them -- including in FEAT.
        proto_cmds = (
            LsListingHandler.proto_cmds
            if keep_mlsd
            else {
                name: spec
                for name, spec in LsListingHandler.proto_cmds.items()
                if name not in ("MLST", "MLSD")
            }
        )

    handler = Handler
    handler.authorizer = authorizer
    # Quiet: the fixture script reads this process's output for nothing, and a
    # banner on stdout would land in the `eval` its caller runs.
    handler.banner = "legacy test server"

    FTPServer(("127.0.0.1", int(port)), handler).serve_forever()
    return 0


if __name__ == "__main__":
    sys.exit(main())
